/**
 * The console shell: session bootstrap, the signed-in frame, the pane navigation, the requirement
 * every view is scoped to, and the one place a `401` is turned into the login screen.
 *
 * Five things live here and nowhere else:
 *
 * 1. **Session bootstrap.** A reload has a cookie but no CSRF token in memory, so the shell calls
 *    `GET /api/v1/auth/session` once on mount. Its `401` is not an error to render — it means "not
 *    signed in", and the shell goes straight to the login form. Every *other* failure (a Hub `5xx`, a
 *    dead network) is an error the operator must see and can retry: rendering the login form there
 *    would tell an administrator their session expired when it did not.
 * 2. **Expiry.** Any later `401` reaches this file through `api/client.ts` → `onUnauthorized` and
 *    drops the shell to the same login form, disconnecting the live store on the way out. No view
 *    has to know how a session ends.
 * 3. **Wiring.** The signed-in shell connects [`SseStore`] to the Hub's event stream and disconnects
 *    it on logout/unmount, so the console never holds a stream it is not showing.
 * 4. **Identity.** "Signed in as …" is rendered here and only here; the views say nothing about who
 *    is signed in, so that fact cannot drift between shell and view.
 * 5. **The requirement on screen.** The Hub is the authority on projects and briefs, so the shell
 *    selects one from the live snapshot (`projectsById` / `briefsById`) and passes the pair down to
 *    the views that are scoped by it — the Spec Studio is scoped by a project *and* a brief, the DAG
 *    board by a brief. Defaulting to the first project and its first brief is what makes a
 *    signed-in reload land on a working screen instead of an empty one.
 *
 * Navigation is one nav bar: the Attention Inbox (M5-T2), the Spec Studio (M5-T3), the Pipeline DAG
 * Board and the Fleet Monitor (M5-T4) beside the Worker token console (M5-T1).
 *
 * # Why the views are imported, not resolved
 *
 * Every M5 view is in the tree, so they are imported statically and each one is given *its own*
 * exported props interface. That matters more than it looks: this file used to resolve
 * `views/*.tsx` through a build-time glob and hand the component
 * `ComponentType<Record<string, unknown>>`, which turned every required prop into an
 * unchecked wish — a missing `SpecStudio.projectId` compiled and shipped. `docs/specs/m5-panel-web.md`
 * US15 asks for the opposite ("any contract mismatch fails `pnpm --filter panel-web typecheck`"), and
 * a static import with the real prop type is the only way to get it.
 *
 * @see docs/specs/m5-panel-web.md §Solution §2 (the Attention Inbox is the landing view)
 */
import { useCallback, useEffect, useState } from "react";
import type { ReactElement } from "react";

import { ApiError, PanelClient } from "./api/client";
import type { AcceptanceBundle } from "./api/client";
import type { WorkerWarningEntry } from "./api/events";
import type { ProjectResponse, SessionResponse } from "./api/hub_rest";
import { SseStore } from "./api/sse_store";
import type { PanelState } from "./api/sse_store";
import { selectOpenCards } from "./api/sse_store";
import { messageOf } from "./lib/format";
import { usePanelState } from "./lib/use_panel_state";
import {
  AttentionInbox,
  isStage4OfferCard,
  targetPaneForCard,
} from "./views/AttentionInbox";
import { AuthAndTokens, ProjectRegistrationPanel } from "./views/AuthAndTokens";
import type { ClipboardWriter } from "./views/AuthAndTokens";
import { FleetMonitor, type FleetSessionTarget } from "./views/FleetMonitor";
import { PipelineDagBoard } from "./views/PipelineDagBoard";
import { SpecStudio } from "./views/SpecStudio";

export { targetPaneForCard };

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

/** Sentinel option value in `RequirementPicker` for authoring Brief #2+ on an existing project. */
export const NEW_BRIEF_SELECTION = "__new_brief__";

/** Callback for cross-pane navigation from an AttentionCard to its detail pane. */
export type InspectCardHandler = (
  projectId: string,
  briefId: string | null,
  targetPane: PaneId,
) => void;

/**
 * Everything every view in this console is given, in one typed object.
 *
 * A view takes what it needs out of it, and each `pane` branch below passes the view *its own*
 * interface, so dropping a required prop is a compile error at the branch that renders it.
 */
export interface ViewProps {
  /** The REST client every decision goes through. */
  client: PanelClient;
  /** The signed-in session, or `null` on the login screen. */
  session: SessionResponse | null;
  /** Called with the new session on login, and with `null` on logout or expiry. */
  onSessionChange: (session: SessionResponse | null) => void;
  /** The live store itself, for the views that subscribe on their own. */
  store?: SseStore;
  /** The live snapshot, or `null` before the first one arrives. */
  state: PanelState | null;
  /** Clock forwarded to the views, injected for a fixed "now" in tests. */
  now?: () => number;
  /** Clipboard forwarded to the token console. */
  clipboard?: ClipboardWriter;
  /** The project the requirement views are scoped to; `null` until the Hub reports one. */
  projectId: string | null;
  /** The brief the requirement views are scoped to; `null` when authoring a new brief or none exists. */
  briefId: string | null;
  /** The Stage 4 bundle of `briefId`, as the Hub persisted it; `null` when it has none. */
  bundle: AcceptanceBundle | null;
  /** Jump to a card's owning project, brief, and target pane (`spec-studio` / `pipeline-dag`). */
  onInspectCard: InspectCardHandler;
  /** Live feedback handler wired to `POST /api/v1/sessions/{session_id}/feedback`. */
  onInjectFeedback: (target: FleetSessionTarget, feedback: string) => Promise<void>;
  /** Live abort handler wired to `POST /api/v1/sessions/{session_id}/abort`. */
  onAbortSession: (target: FleetSessionTarget) => Promise<void>;
  /** Worker environment warnings streamed over SSE (`worker_warning`). */
  warnings: readonly WorkerWarningEntry[];
  /** Merged projects list (live store + newly created/rebound projects). */
  projects: readonly ProjectResponse[];
  /** Record a newly created or rebound project so the shell updates immediately. */
  onProjectSaved: (project: ProjectResponse, options?: { select?: boolean }) => void;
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
export type PaneId = (typeof PANES)[number]["id"];

/**
 * The landing pane: the Attention Inbox.
 *
 * `docs/specs/m5-panel-web.md` User Story 1 asks the console to "land directly on the Attention
 * Inbox", `GLOSSARY.md` §5 calls it "the default landing view of `panel-web`", and
 * `docs/architecture.md` says the same. The console's whole premise is that the top card is the
 * decision blocking the most work, so that is what a signed-in reload opens on.
 */
const LANDING_PANE: PaneId = "inbox";

/** The console shell. */
export function App({ client, store, now, clipboard }: AppProps): ReactElement {
  const [session, setSession] = useState<SessionResponse | null>(null);
  const [bootstrapping, setBootstrapping] = useState(true);
  const [bootstrapError, setBootstrapError] = useState<string | null>(null);
  // Bumped by the retry button to re-run the bootstrap effect.
  const [bootstrapAttempt, setBootstrapAttempt] = useState(0);
  const [pane, setPane] = useState<PaneId>(LANDING_PANE);
  // The Commander's own pick, when they made one; the snapshot's first project/brief otherwise.
  const [pickedProjectId, setPickedProjectId] = useState<string | null>(null);
  const [pickedBriefId, setPickedBriefId] = useState<string | null>(null);
  const [knownBriefIdsBeforeNew, setKnownBriefIdsBeforeNew] = useState<ReadonlySet<string> | null>(
    null,
  );
  const [localProjects, setLocalProjects] = useState<Record<string, ProjectResponse>>({});
  const [bundle, setBundle] = useState<AcceptanceBundle | null>(null);

  // Expiry is a shell concern: one handler, one transition, whoever hit the `401`.
  useEffect(() => {
    client.onUnauthorized = () => setSession(null);
    return () => {
      client.onUnauthorized = undefined;
    };
  }, [client]);

  // Clear local shell selections whenever a session ends so nothing leaks across logout/re-login.
  useEffect(() => {
    if (session !== null) return;
    setPickedProjectId(null);
    setPickedBriefId(null);
    setKnownBriefIdsBeforeNew(null);
    setLocalProjects({});
    setBundle(null);
    setPane(LANDING_PANE);
  }, [session]);

  // A reloaded tab holds a cookie but no CSRF token: ask the Hub for it once (again on retry).
  useEffect(() => {
    let cancelled = false;
    setBootstrapping(true);
    setBootstrapError(null);
    void (async () => {
      try {
        const recovered = await client.currentSession();
        if (!cancelled) setSession(recovered);
      } catch (failure) {
        if (cancelled) return;
        // A `401` here is simply "not signed in" — the login form is already what renders. Anything
        // else (a Hub `5xx`, a transport failure) is an outage the operator must see, not a logout.
        if (failure instanceof ApiError && failure.isUnauthenticated) return;
        setBootstrapError(messageOf(failure));
      } finally {
        if (!cancelled) setBootstrapping(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, bootstrapAttempt]);

  // The live stream follows the session, so logging out closes it.
  useEffect(() => {
    if (store === undefined || session === null) return;
    void store.connect();
    return () => {
      store.disconnect();
    };
  }, [store, session]);

  const state = usePanelState(store);

  // Drop local project overrides once the live store snapshot has caught up with the same binding.
  useEffect(() => {
    if (state === null) return;
    setLocalProjects((current) => {
      let changed = false;
      const next: Record<string, ProjectResponse> = {};
      for (const [id, local] of Object.entries(current)) {
        const live = state.projectsById[id];
        if (live !== undefined && live.worker_id === local.worker_id) {
          changed = true;
          continue;
        }
        next[id] = local;
      }
      return changed ? next : current;
    });
  }, [state]);

  // The requirement on screen: the Commander's pick when it still exists, the snapshot's first
  // project and that project's first brief otherwise. Both come from the Hub's own records.
  const mergedProjectsById: Record<string, ProjectResponse> = { ...(state?.projectsById ?? {}) };
  for (const [id, local] of Object.entries(localProjects)) {
    const live = mergedProjectsById[id];
    mergedProjectsById[id] =
      live === undefined ? local : { ...live, worker_id: local.worker_id };
  }
  const projects = Object.values(mergedProjectsById).sort((a, b) =>
    a.project_id.localeCompare(b.project_id),
  );
  const projectId =
    projects.find((project) => project.project_id === pickedProjectId)?.project_id ??
    projects[0]?.project_id ??
    null;
  const briefs = (state === null ? [] : Object.values(state.briefsById))
    .filter((brief) => brief.project_id === projectId)
    .sort((a, b) => a.brief_id.localeCompare(b.brief_id));
  const creatingNewBrief = pickedBriefId === NEW_BRIEF_SELECTION;
  const briefId = creatingNewBrief
    ? null
    : (briefs.find((brief) => brief.brief_id === pickedBriefId)?.brief_id ??
      briefs[0]?.brief_id ??
      null);

  // When the Commander is in "+ New Brief" mode and a newly frozen brief arrives for this project,
  // switch the picker straight to it so Stage 2 opens live without staying stuck on "+ New Brief".
  useEffect(() => {
    if (!creatingNewBrief || knownBriefIdsBeforeNew === null) return;
    const added = briefs.find((brief) => !knownBriefIdsBeforeNew.has(brief.brief_id));
    if (added !== undefined) {
      setPickedBriefId(added.brief_id);
      setKnownBriefIdsBeforeNew(null);
    }
  }, [creatingNewBrief, knownBriefIdsBeforeNew, briefs]);

  // The Stage 4 bundle is a REST read, not a frame (`panel_hub::web_api::acceptance_bundle_route`):
  // it is fetched once for the requirement on screen, and only when a sign-off or Stage 4 recovery
  // card is actually open. "Open" is `selectOpenCards`'s rule, the same one the inbox renders.
  const signOffOffered =
    state !== null &&
    briefId !== null &&
    selectOpenCards(state).some(
      (card) => card.brief_id === briefId && isStage4OfferCard(card),
    );
  useEffect(() => {
    setBundle(null);
    if (!signOffOffered || briefId === null) return;
    let cancelled = false;
    void (async () => {
      try {
        const reply = await client.acceptanceBundle(briefId);
        if (!cancelled) setBundle(reply.bundle);
      } catch {
        // A failed read is not a failure of the board: it renders the sign-off card's own summary
        // and says the bundle detail is not on screen. The next resolve re-reads it.
        if (!cancelled) setBundle(null);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, briefId, signOffOffered]);

  const logout = useCallback(async (): Promise<void> => {
    try {
      await client.logout();
    } catch {
      // An already-dead session is still a logout: drop the local session either way.
    } finally {
      setSession(null);
    }
  }, [client]);

  const handleInspectCard = useCallback<InspectCardHandler>(
    (targetProjectId, targetBriefId, targetPane) => {
      setPickedProjectId(targetProjectId);
      setPickedBriefId(targetBriefId);
      setKnownBriefIdsBeforeNew(null);
      setPane(targetPane);
    },
    [],
  );

  const handleInjectFeedback = useCallback(
    async (target: FleetSessionTarget, feedback: string): Promise<void> => {
      await client.injectSessionFeedback(target.session_id, feedback);
    },
    [client],
  );

  const handleAbortSession = useCallback(
    async (target: FleetSessionTarget): Promise<void> => {
      await client.abortSession(target.session_id);
    },
    [client],
  );

  const handleProjectSaved = useCallback(
    (project: ProjectResponse, options?: { select?: boolean }): void => {
      setLocalProjects((current) => ({ ...current, [project.project_id]: project }));
      if (options?.select) {
        setPickedProjectId(project.project_id);
        setPickedBriefId(null);
        setKnownBriefIdsBeforeNew(null);
      }
    },
    [],
  );

  const viewProps: ViewProps = {
    client,
    session,
    onSessionChange: setSession,
    ...(store === undefined ? {} : { store }),
    state,
    ...(now === undefined ? {} : { now }),
    ...(clipboard === undefined ? {} : { clipboard }),
    projectId,
    briefId,
    bundle,
    onInspectCard: handleInspectCard,
    onInjectFeedback: handleInjectFeedback,
    onAbortSession: handleAbortSession,
    warnings: state?.workerWarnings ?? [],
    projects,
    onProjectSaved: handleProjectSaved,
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
      ) : bootstrapError !== null ? (
        <section className="bootstrap-error" role="alert" data-testid="bootstrap-error">
          <h2>The Hub could not be reached</h2>
          <p>{bootstrapError}</p>
          <button type="button" onClick={() => setBootstrapAttempt((attempt) => attempt + 1)}>
            Try again
          </button>
        </section>
      ) : session !== null ? (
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
          <RequirementPicker
            projects={projects.map((project) => ({
              project_id: project.project_id,
              name: project.name,
            }))}
            briefs={briefs.map((brief) => ({
              brief_id: brief.brief_id,
              title: brief.requirement.title,
            }))}
            projectId={projectId}
            briefId={briefId}
            creatingNewBrief={creatingNewBrief}
            onProjectChange={(nextProjectId) => {
              // A brief belongs to one project, so the pick is dropped with its project.
              setPickedProjectId(nextProjectId);
              setPickedBriefId(null);
              setKnownBriefIdsBeforeNew(null);
            }}
            onBriefChange={(nextBriefId) => {
              if (nextBriefId === NEW_BRIEF_SELECTION) {
                setKnownBriefIdsBeforeNew(new Set(briefs.map((brief) => brief.brief_id)));
                setPickedBriefId(NEW_BRIEF_SELECTION);
                setPane("spec-studio");
                return;
              }
              setKnownBriefIdsBeforeNew(null);
              setPickedBriefId(nextBriefId);
            }}
          />
          <div className="pane" data-testid={`pane-${pane}`}>
            <Pane pane={pane} view={viewProps} />
          </div>
        </>
      ) : (
        <AuthAndTokens {...viewProps} />
      )}
    </main>
  );
}

/**
 * The requirement every scoped view renders: one project, one of its briefs.
 *
 * The Hub's records are the options — nothing here invents a project or a brief — and the select is
 * only rendered once the snapshot carries one, so an empty Hub shows no picker rather than an empty
 * dropdown claiming a choice exists.
 */
function RequirementPicker({
  projects,
  briefs,
  projectId,
  briefId,
  creatingNewBrief,
  onProjectChange,
  onBriefChange,
}: {
  projects: readonly { project_id: string; name: string }[];
  briefs: readonly { brief_id: string; title: string }[];
  projectId: string | null;
  briefId: string | null;
  creatingNewBrief: boolean;
  onProjectChange: (projectId: string) => void;
  onBriefChange: (briefId: string) => void;
}): ReactElement | null {
  if (projectId === null) return null;
  return (
    <div className="requirement-picker" data-testid="requirement-picker">
      <label htmlFor="requirement-project">Project</label>
      <select
        id="requirement-project"
        value={projectId}
        onChange={(event) => onProjectChange(event.target.value)}
      >
        {projects.map((project) => (
          <option key={project.project_id} value={project.project_id}>
            {project.name}
          </option>
        ))}
      </select>
      <label htmlFor="requirement-brief">Requirement</label>
      <select
        id="requirement-brief"
        value={creatingNewBrief ? NEW_BRIEF_SELECTION : (briefId ?? "")}
        disabled={briefs.length === 0}
        onChange={(event) => onBriefChange(event.target.value)}
      >
        {briefs.length === 0 ? (
          <option value="">No brief frozen yet</option>
        ) : (
          <>
            {briefs.map((brief) => (
              <option key={brief.brief_id} value={brief.brief_id}>
                {brief.title}
              </option>
            ))}
            <option value={NEW_BRIEF_SELECTION}>+ New Brief</option>
          </>
        )}
      </select>
    </div>
  );
}

/** The pane on screen, each view given its own props interface. */
function Pane({ pane, view }: { pane: PaneId; view: ViewProps }): ReactElement {
  const { client, session, state, store, now, clipboard, projectId, briefId, bundle } = view;

  if (pane === "tokens") {
    return (
      <AuthAndTokens
        client={client}
        session={session}
        onSessionChange={view.onSessionChange}
        projects={view.projects}
        onProjectSaved={view.onProjectSaved}
        {...(now === undefined ? {} : { now })}
        {...(clipboard === undefined ? {} : { clipboard })}
      />
    );
  }
  if (state === null) {
    return <p>Waiting for the Hub&apos;s live state…</p>;
  }

  switch (pane) {
    case "inbox":
      return (
        <AttentionInbox
          state={state}
          client={client}
          onInspectCard={view.onInspectCard}
          {...(now === undefined ? {} : { now })}
        />
      );
    case "spec-studio":
      return store === undefined ? (
        <p>The Spec Studio needs the live store the shell connects.</p>
      ) : projectId === null ? (
        <section className="empty-project" data-testid="no-project">
          <p>The Hub reports no project yet, so there is no baseline to scope a brief from.</p>
          <ProjectRegistrationPanel
            client={client}
            onProjectCreated={(created) => view.onProjectSaved(created, { select: true })}
          />
        </section>
      ) : (
        <SpecStudio
          key={`${projectId}:${briefId ?? NEW_BRIEF_SELECTION}`}
          client={client}
          store={store}
          projectId={projectId}
          briefId={briefId}
          {...(now === undefined ? {} : { now })}
        />
      );
    case "pipeline-dag":
      return (
        <PipelineDagBoard
          state={state}
          client={client}
          {...(briefId === null ? {} : { briefId })}
          bundle={bundle}
        />
      );
    case "fleet":
      return (
        <FleetMonitor
          state={state}
          warnings={view.warnings}
          onInjectFeedback={view.onInjectFeedback}
          onAbortSession={view.onAbortSession}
          {...(now === undefined ? {} : { now })}
        />
      );
  }
}
