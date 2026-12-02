/**
 * The console shell: session bootstrap, the Precision Mission Control workbench frame,
 * single semantic pane navigation (collapsible desktop sidebar / mobile bottom tabs),
 * the requirement every view is scoped to, and the one place a `401` turns into the login screen.
 *
 * @see docs/specs/m5-panel-web.md §Solution §2 (the Attention Inbox is the landing view)
 * @see docs/specs/panel-web-ui-redesign.md §6.1
 */
import "./i18n";
import { AlertCircle, Command, FolderGit2, Loader2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { ApiError, PanelClient } from "./api/client";
import type { AcceptanceBundle } from "./api/client";
import type { WorkerWarningEntry } from "./api/events";
import type { ProjectResponse, SessionResponse } from "./api/hub_rest";
import { SseStore, selectAgentFleet, selectOpenCards } from "./api/sse_store";
import type { PanelState } from "./api/sse_store";
import { CommandPalette } from "./components/command";
import { RequirementPicker, Sidebar, Topbar } from "./components/layout";
import { Button, Card } from "./components/ui";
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

const SIDEBAR_COLLAPSED_KEY = "panel-sidebar-collapsed";

function readSidebarCollapsed(): boolean {
  try {
    return globalThis.localStorage?.getItem(SIDEBAR_COLLAPSED_KEY) === "true";
  } catch {
    return false;
  }
}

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

/** Which pane is on screen. */
export type PaneId = "inbox" | "spec-studio" | "pipeline-dag" | "fleet" | "tokens";

/** The landing pane: the Attention Inbox (`GLOSSARY.md` §5). */
const LANDING_PANE: PaneId = "inbox";

/** The console shell. */
export function App({ client, store, now, clipboard }: AppProps): ReactElement {
  const { t } = useTranslation();
  const [session, setSession] = useState<SessionResponse | null>(null);
  const [bootstrapping, setBootstrapping] = useState(true);
  const [bootstrapError, setBootstrapError] = useState<string | null>(null);
  // Bumped by the retry button to re-run the bootstrap effect.
  const [bootstrapAttempt, setBootstrapAttempt] = useState(0);
  const [pane, setPane] = useState<PaneId>(LANDING_PANE);
  const [sidebarCollapsed, setSidebarCollapsed] = useState<boolean>(() => readSidebarCollapsed());
  const [paletteOpen, setPaletteOpen] = useState(false);
  // The Commander's own pick, when they made one; the snapshot's first project/brief otherwise.
  const [pickedProjectId, setPickedProjectId] = useState<string | null>(null);
  const [pickedBriefId, setPickedBriefId] = useState<string | null>(null);
  const [knownBriefIdsBeforeNew, setKnownBriefIdsBeforeNew] = useState<ReadonlySet<string> | null>(
    null,
  );
  const [localProjects, setLocalProjects] = useState<Record<string, ProjectResponse>>({});
  const [bundle, setBundle] = useState<AcceptanceBundle | null>(null);

  const toggleSidebar = useCallback(() => {
    setSidebarCollapsed((current) => {
      const next = !current;
      try {
        globalThis.localStorage?.setItem(SIDEBAR_COLLAPSED_KEY, String(next));
      } catch {
        // Ignore storage write failure.
      }
      return next;
    });
  }, []);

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
    setPaletteOpen(false);
    setPane(LANDING_PANE);
  }, [session]);

  // Global Cmd+K / Ctrl+K command palette shortcut (disabled while unauthenticated).
  useEffect(() => {
    if (session === null) return;
    const onKeyDown = (event: KeyboardEvent): void => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPaletteOpen((open) => !open);
      }
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => window.removeEventListener("keydown", onKeyDown, { capture: true });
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
  // card is actually open.
  const openCards = state === null ? [] : selectOpenCards(state);
  const openCardCount = openCards.length;
  const hasTier2Open = openCards.some((card) => card.tier === "tier_2");
  const activeSessionCount = state === null ? 0 : selectAgentFleet(state).length;

  const signOffOffered =
    briefId !== null &&
    openCards.some((card) => card.brief_id === briefId && isStage4OfferCard(card));

  useEffect(() => {
    setBundle(null);
    if (!signOffOffered || briefId === null) return;
    let cancelled = false;
    void (async () => {
      try {
        const reply = await client.acceptanceBundle(briefId);
        if (!cancelled) setBundle(reply.bundle);
      } catch {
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

  if (bootstrapping) {
    return (
      <main className="min-h-dvh flex items-center justify-center bg-canvas px-4 text-ink">
        <Card className="w-full max-w-sm text-center py-8 space-y-3">
          <div className="mx-auto flex size-10 items-center justify-center rounded-full bg-accent-soft text-accent border border-accent-border">
            <Loader2
              className="size-5 motion-safe:animate-spin"
              strokeWidth={1.75}
              aria-hidden="true"
            />
          </div>
          <p className="text-sm font-medium text-ink-secondary">{t("common.loading")}</p>
        </Card>
      </main>
    );
  }

  if (bootstrapError !== null) {
    return (
      <main className="min-h-dvh flex items-center justify-center bg-canvas px-4 text-ink">
        <Card
          className="w-full max-w-md border-danger-border border-l-4 border-l-danger space-y-4"
          role="alert"
          data-testid="bootstrap-error"
        >
          <div className="flex items-start gap-3">
            <AlertCircle
              className="mt-0.5 size-5 shrink-0 text-danger"
              strokeWidth={1.75}
              aria-hidden="true"
            />
            <div className="space-y-1">
              <h2 className="text-base font-semibold text-ink">{t("shell.bootstrapErrorTitle")}</h2>
              <p className="text-sm text-ink-secondary">{bootstrapError}</p>
            </div>
          </div>
          <div className="flex justify-end">
            <Button
              variant="primary"
              onClick={() => setBootstrapAttempt((attempt) => attempt + 1)}
            >
              {t("common.retry")}
            </Button>
          </div>
        </Card>
      </main>
    );
  }

  if (session === null) {
    return (
      <main className="min-h-dvh bg-canvas text-ink">
        <AuthAndTokens {...viewProps} />
      </main>
    );
  }

  return (
    <div className="min-h-dvh flex flex-col md:flex-row bg-canvas text-ink">
      <Sidebar
        pane={pane}
        onSelectPane={setPane}
        openCardCount={openCardCount}
        hasTier2Open={hasTier2Open}
        activeSessionCount={activeSessionCount}
        collapsed={sidebarCollapsed}
        onToggleCollapse={toggleSidebar}
        username={session.username}
        onLogout={() => void logout()}
      />

      <div className="flex min-w-0 flex-1 flex-col pb-[calc(64px+env(safe-area-inset-bottom))] md:pb-0">
        <Topbar
          connection={state?.connection ?? null}
          commandSlot={
            <button
              type="button"
              data-testid="command-palette-trigger"
              onClick={() => setPaletteOpen(true)}
              title={t("shell.openCommandPalette")}
              className="inline-flex h-8 items-center gap-1.5 rounded-[8px] border border-border-subtle bg-elevated px-2.5 text-xs text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
            >
              <Command className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("shell.commandShortcutHint")}</span>
              <kbd className="rounded border border-border-subtle bg-panel px-1 py-0.5 font-mono-tabular text-[10px] text-ink-secondary">
                ⌘K
              </kbd>
            </button>
          }
          requirementPicker={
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
              newBriefValue={NEW_BRIEF_SELECTION}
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
          }
        />

        <main
          className="mx-auto w-full max-w-[1360px] min-w-0 flex-1 px-3 py-4 md:px-6 md:py-6"
          data-testid={`pane-${pane}`}
        >
          <Pane pane={pane} view={viewProps} />
        </main>
      </div>

      <CommandPalette
        open={paletteOpen}
        onClose={() => setPaletteOpen(false)}
        onSelectPane={setPane}
        projects={projects}
        onSelectProject={(nextProjectId) => {
          setPickedProjectId(nextProjectId);
          setPickedBriefId(null);
          setKnownBriefIdsBeforeNew(null);
        }}
        briefs={briefs}
        onSelectBrief={(nextBriefId) => {
          setKnownBriefIdsBeforeNew(null);
          setPickedBriefId(nextBriefId);
        }}
        hasActiveProject={projectId !== null}
        onNewBrief={() => {
          setKnownBriefIdsBeforeNew(new Set(briefs.map((brief) => brief.brief_id)));
          setPickedBriefId(NEW_BRIEF_SELECTION);
          setPane("spec-studio");
        }}
        onToggleSidebar={toggleSidebar}
      />
    </div>
  );
}

/** The pane on screen, each view given its own props interface. */
function Pane({ pane, view }: { pane: PaneId; view: ViewProps }): ReactElement {
  const { t } = useTranslation();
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
    return (
      <Card className="py-8 text-center text-sm text-ink-secondary">
        {t("shell.waitingForState")}
      </Card>
    );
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
        <Card className="py-6 text-sm text-ink-secondary">{t("spec.needStore")}</Card>
      ) : projectId === null ? (
        <section className="space-y-4" data-testid="no-project">
          <Card className="flex items-start gap-3">
            <FolderGit2
              className="mt-0.5 size-5 shrink-0 text-accent"
              strokeWidth={1.75}
              aria-hidden="true"
            />
            <p className="text-sm text-ink-secondary m-0">{t("shell.noProjectNotice")}</p>
          </Card>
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
