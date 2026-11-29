/**
 * The console shell: session bootstrap, the signed-in frame, the pane navigation, and the one place
 * a `401` is turned into the login screen.
 *
 * Five things live here and nowhere else:
 *
 * 1. **Session bootstrap.** A reload has a cookie but no CSRF token in memory, so the shell calls
 *    `GET /api/v1/auth/session` once on mount. Its `401` is not an error to render — it means "not
 *    signed in", and the shell goes straight to the login form.
 * 2. **Expiry.** Any other `401` reaches this file through `api/client.ts` → `onUnauthorized` and
 *    drops the shell to the same login form, disconnecting the live store on the way out. No view
 *    has to know how a session ends.
 * 3. **Wiring.** The signed-in shell connects [`SseStore`] to the Hub's event stream and disconnects
 *    it on logout/unmount, so the console never holds a stream it is not showing.
 * 4. **Identity.** "Signed in as …" is rendered here and only here; the views say nothing about who
 *    is signed in, so that fact cannot drift between shell and view.
 * 5. **Navigation.** Every M5 view is reached from one nav bar: the Attention Inbox (M5-T2), the Spec
 *    Studio (M5-T3), the Pipeline DAG Board and the Fleet Monitor (M5-T4) beside the Worker token
 *    console (M5-T1). The board and the monitor are driven by the same live snapshot the shell
 *    already subscribes to, so a `ticket_status_changed` or an `agent_telemetry` frame re-renders
 *    them without either view holding a subscription of its own.
 *
 * # Why the two Stage 2 views are resolved, not imported
 *
 * M5-T2 and M5-T3 land in parallel on their own branches, so this file cannot assume
 * `views/AttentionInbox.tsx` or `views/SpecStudio.tsx` is in the tree it is compiled against — a
 * static import of a missing module would fail `pnpm --filter panel-web typecheck` on every branch
 * that has not merged them yet. The build-time module glob below records whichever of the two exist,
 * and the pane says so plainly when one is absent instead of breaking the shell.
 */
import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import type { ComponentType, ReactElement } from "react";

import { PanelClient } from "./api/client";
import type { SessionResponse } from "./api/hub_rest";
import { SseStore } from "./api/sse_store";
import type { PanelState } from "./api/sse_store";
import { AuthAndTokens } from "./views/AuthAndTokens";
import type { ClipboardWriter } from "./views/AuthAndTokens";
import { FleetMonitor } from "./views/FleetMonitor";
import { PipelineDagBoard } from "./views/PipelineDagBoard";

declare global {
  interface ImportMeta {
    /**
     * Vite's build-time module glob (`vite/client`'s declaration, restated here so this file does not
     * depend on a `vite-env.d.ts` another branch may or may not have added).
     */
    glob(pattern: string, options?: { eager?: boolean }): Record<string, Record<string, unknown>>;
  }
}

/**
 * The views this shell renders, resolved at build time by their agreed module paths.
 *
 * Empty when the view's branch has not landed; see the module docs.
 */
const VIEW_MODULES = import.meta.glob("./views/*.tsx", { eager: true });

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

/** The props every view in this console is given. */
interface ViewProps {
  client: PanelClient;
  session: SessionResponse | null;
  onSessionChange: (session: SessionResponse | null) => void;
  now?: () => number;
  clipboard?: ClipboardWriter;
}

/** The panes the nav bar offers, in reading order. */
const PANES = [
  { id: "inbox", label: "Attention Inbox" },
  { id: "spec-studio", label: "Spec Studio" },
  { id: "pipeline-dag", label: "Pipeline DAG" },
  { id: "fleet", label: "Fleet Monitor" },
  { id: "tokens", label: "Worker Tokens" },
] as const;

/** Which pane is on screen. */
type PaneId = (typeof PANES)[number]["id"];

/**
 * The landing pane.
 *
 * The Worker token console, deliberately: it is the one view whose module is guaranteed present, so
 * a signed-in reload always lands on a working screen. Promoting the Attention Inbox to the landing
 * pane is a one-line change once M5-T2's view is merged (`docs/specs/m5-panel-web.md` §Solution §2).
 */
const LANDING_PANE: PaneId = "tokens";

/** The console shell. */
export function App({ client, store, now, clipboard }: AppProps): ReactElement {
  const [session, setSession] = useState<SessionResponse | null>(null);
  const [bootstrapping, setBootstrapping] = useState(true);
  const [pane, setPane] = useState<PaneId>(LANDING_PANE);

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

  const viewProps: ViewProps = {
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
        session !== null && (
          <>
            <nav aria-label="Views">
              {PANES.map((candidate) => (
                <button
                  key={candidate.id}
                  type="button"
                  aria-pressed={pane === candidate.id}
                  onClick={() => setPane(candidate.id)}
                >
                  {candidate.label}
                </button>
              ))}
            </nav>
            <div className="pane" data-testid={`pane-${pane}`}>
              <Pane
                pane={pane}
                state={state}
                viewProps={viewProps}
                {...(store === undefined ? {} : { store })}
                {...(now === undefined ? {} : { now })}
              />
            </div>
          </>
        )
      )}
      {bootstrapping === false && session === null && <AuthAndTokens {...viewProps} />}
    </main>
  );
}

/** The pane on screen. */
function Pane({
  pane,
  state,
  viewProps,
  store,
  now,
}: {
  pane: PaneId;
  state: PanelState | null;
  viewProps: ViewProps;
  /** The store itself, forwarded to the parallel views that may want to subscribe on their own. */
  store?: SseStore;
  now?: () => number;
}): ReactElement {
  if (pane === "tokens") return <AuthAndTokens {...viewProps} />;
  if (state === null) return <p>Waiting for the Hub's live state…</p>;

  switch (pane) {
    case "pipeline-dag":
      return <PipelineDagBoard state={state} client={viewProps.client} />;
    case "fleet":
      return <FleetMonitor state={state} {...(now === undefined ? {} : { now })} />;
    case "inbox":
      return (
        <ParallelView
          name="AttentionInbox"
          state={state}
          viewProps={viewProps}
          {...(store === undefined ? {} : { store })}
        />
      );
    case "spec-studio":
      return (
        <ParallelView
          name="SpecStudio"
          state={state}
          viewProps={viewProps}
          {...(store === undefined ? {} : { store })}
        />
      );
  }
}

/**
 * A view whose branch may not have landed yet (M5-T2's `AttentionInbox`, M5-T3's `SpecStudio`).
 *
 * When it has, it receives the shell's own props — the client, the session, the live snapshot and
 * the clock — because those are what every view in this console is given.
 */
function ParallelView({
  name,
  state,
  viewProps,
  store,
}: {
  name: "AttentionInbox" | "SpecStudio";
  state: PanelState;
  viewProps: ViewProps;
  store?: SseStore;
}): ReactElement {
  const view = optionalView(name);
  if (view === null) {
    return <p>The {name} view is not part of this build yet.</p>;
  }
  const View = view.component;
  return <View {...viewProps} {...(store === undefined ? {} : { store })} state={state} />;
}

/** Find a view module by its agreed path, or `null` when that branch has not landed. */
function optionalView(name: string): { component: ComponentType<Record<string, unknown>> } | null {
  const module = VIEW_MODULES[`./views/${name}.tsx`];
  const component = module?.[name];
  if (typeof component !== "function") return null;
  return { component: component as ComponentType<Record<string, unknown>> };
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
