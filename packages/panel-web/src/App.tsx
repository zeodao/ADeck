/**
 * The console shell: session bootstrap, hash-routed workbench frame,
 * Project -> Brief navigation tree, and the one place a `401` turns into the login screen.
 *
 * @see .scratch/brief-workspace/spec.md §3
 * @see docs/specs/panel-web-ui-redesign.md §6.1
 */
import "./i18n";
import {
  Activity,
  AlertCircle,
  FolderGit2,
  FolderKanban,
  KeyRound,
  Layers,
  Loader2,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { ApiError, PanelClient } from "./api/client";
import type { AcceptanceBundle } from "./api/client";
import type { WorkerWarningEntry } from "./api/events";
import type { BriefSummary, ProjectResponse, SessionResponse } from "./api/hub_rest";
import { SseStore, selectAgentFleet, selectOpenCards } from "./api/sse_store";
import type { PanelState } from "./api/sse_store";
import { CommandPalette } from "./components/command";
import { type ShellPaneId, Topbar, type TopbarSegmentId } from "./components/layout";
import { AlertBanner, Button, Card } from "./components/ui";
import { isBriefArchived } from "./lib/brief_archive";
import { useBrowserNotifications } from "./lib/browser_notifications";
import { messageOf } from "./lib/format";
import {
  lastReachedStage,
  navigate,
  parseHash,
  stageIndex,
  useRoute,
  type Route,
} from "./lib/router";
import { usePanelState } from "./lib/use_panel_state";
import {
  AttentionInbox,
  type InspectTargetStage,
  isStage4OfferCard,
  targetPaneForCard,
  targetStageForCard,
} from "./views/AttentionInbox";
import { AuthAndTokens, ProjectRegistrationPanel } from "./views/AuthAndTokens";
import type { ClipboardWriter } from "./views/AuthAndTokens";
import { BriefWorkspace } from "./views/BriefWorkspace";
import { FleetMonitor, type FleetSessionTarget } from "./views/FleetMonitor";

export { targetPaneForCard, targetStageForCard };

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

/** Callback for cross-view navigation from an AttentionCard to its owning stage. */
export type InspectCardHandler = (
  projectId: string,
  briefId: string | null,
  targetStage: InspectTargetStage,
) => void;

export interface ViewProps {
  client: PanelClient;
  session: SessionResponse | null;
  onSessionChange: (session: SessionResponse | null) => void;
  store?: SseStore;
  state: PanelState | null;
  now?: () => number;
  clipboard?: ClipboardWriter;
  projectId: string | null;
  briefId: string | null;
  bundle: AcceptanceBundle | null;
  onInspectCard: InspectCardHandler;
  onInjectFeedback: (target: FleetSessionTarget, feedback: string) => Promise<void>;
  onAbortSession: (target: FleetSessionTarget) => Promise<void>;
  warnings: readonly WorkerWarningEntry[];
  projects: readonly ProjectResponse[];
  onProjectSaved: (project: ProjectResponse, options?: { select?: boolean }) => void;
}

/** The console shell. */
export function App({ client, store, now, clipboard }: AppProps): ReactElement {
  const { t } = useTranslation();
  const route = useRoute();
  const [session, setSession] = useState<SessionResponse | null>(null);
  const [bootstrapping, setBootstrapping] = useState(true);
  const [bootstrapError, setBootstrapError] = useState<string | null>(null);
  const [bootstrapAttempt, setBootstrapAttempt] = useState(0);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [selectedProjectFilter, setSelectedProjectFilter] = useState<string | null>(null);
  const [showArchived, setShowArchived] = useState(false);
  const [localProjects, setLocalProjects] = useState<Record<string, ProjectResponse>>({});
  const [localBriefs, setLocalBriefs] = useState<Record<string, BriefSummary>>({});
  const [bundle, setBundle] = useState<AcceptanceBundle | null>(null);
  const [routeNotice, setRouteNotice] = useState<string | null>(null);
  const knownBriefsForNewRef = useRef<{ projectId: string; ids: ReadonlySet<string> } | null>(null);

  useEffect(() => {
    client.onUnauthorized = () => setSession(null);
    return () => {
      client.onUnauthorized = undefined;
    };
  }, [client]);

  useEffect(() => {
    if (session !== null) return;
    setLocalProjects({});
    setLocalBriefs({});
    setBundle(null);
    setPaletteOpen(false);
    setRouteNotice(null);
    knownBriefsForNewRef.current = null;
  }, [session]);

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

  useEffect(() => {
    if (store === undefined || session === null) return;
    void store.connect();
    return () => {
      store.disconnect();
    };
  }, [store, session]);

  const state = usePanelState(store);
  const notifications = useBrowserNotifications(state, t);

  useEffect(() => {
    if (state === null || state.snapshotAtMs === null) return;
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

  useEffect(() => {
    if (state === null) return;
    setLocalBriefs((current) => {
      let changed = false;
      const next: Record<string, BriefSummary> = {};
      for (const [id, local] of Object.entries(current)) {
        if (state.briefsById[id] !== undefined) {
          changed = true;
          continue;
        }
        next[id] = local;
      }
      return changed ? next : current;
    });
  }, [state]);

  const mergedProjectsById = useMemo(() => {
    const map: Record<string, ProjectResponse> = { ...(state?.projectsById ?? {}) };
    for (const [id, local] of Object.entries(localProjects)) {
      const live = map[id];
      map[id] = live === undefined ? local : { ...live, worker_id: local.worker_id };
    }
    return map;
  }, [state, localProjects]);

  const openCards = useMemo(() => (state === null ? [] : selectOpenCards(state)), [state]);

  const projects = useMemo(() => {
    const list = Object.values(mergedProjectsById).sort((a, b) =>
      a.project_id.localeCompare(b.project_id),
    );
    const regularProjects = list.filter((p) => !p.is_anonymous);
    const anonProjects = list.filter((p) => {
      if (!p.is_anonymous) return false;
      const hasOpenCards = openCards.some((c) => c.project_id === p.project_id);
      const hasUnmanagedSessions = (state === null ? [] : selectAgentFleet(state)).some(
        (s) => !s.managed,
      );
      return hasOpenCards || hasUnmanagedSessions;
    });
    return [...regularProjects, ...anonProjects];
  }, [mergedProjectsById, openCards, state]);

  const mergedBriefsById = useMemo(() => {
    return { ...(state?.briefsById ?? {}), ...localBriefs };
  }, [state, localBriefs]);

  const allBriefs = useMemo(
    () =>
      Object.values(mergedBriefsById).sort((a, b) =>
        a.brief_id.localeCompare(b.brief_id),
      ),
    [mergedBriefsById],
  );

  const openCardCount = openCards.length;
  const hasTier2Open = openCards.some((card) => card.tier === "tier_2");
  const activeSessionCount = state === null ? 0 : selectAgentFleet(state).length;

  const routeProjectId =
    route.kind === "new-brief" ||
    route.kind === "brief-redirect" ||
    route.kind === "brief-workspace"
      ? route.projectId
      : null;
  const routeBriefId =
    route.kind === "brief-redirect" || route.kind === "brief-workspace" ? route.briefId : null;

  const activeBrief =
    routeBriefId !== null
      ? (mergedBriefsById[routeBriefId] ?? state?.archivedBriefsById?.[routeBriefId])
      : undefined;

  // Snapshot known briefs when entering `#/p/{project_id}/new` so a newly frozen brief opens live.
  useEffect(() => {
    if (route.kind !== "new-brief") {
      knownBriefsForNewRef.current = null;
      return;
    }
    if (
      knownBriefsForNewRef.current === null ||
      knownBriefsForNewRef.current.projectId !== route.projectId
    ) {
      knownBriefsForNewRef.current = {
        projectId: route.projectId,
        ids: new Set(
          allBriefs.filter((b) => b.project_id === route.projectId).map((b) => b.brief_id),
        ),
      };
    } else {
      const added = allBriefs.find(
        (b) => b.project_id === route.projectId && !knownBriefsForNewRef.current?.ids.has(b.brief_id),
      );
      if (added !== undefined) {
        knownBriefsForNewRef.current = null;
        navigate(
          { kind: "brief-redirect", projectId: route.projectId, briefId: added.brief_id },
          { replace: true },
        );
      }
    }
  }, [route, allBriefs]);

  // Fetch archived briefs on demand when the user enables "Show archived".
  const projectIdsKey = useMemo(() => projects.map((p) => p.project_id).join(","), [projects]);
  useEffect(() => {
    if (!showArchived || session === null || store === undefined || projects.length === 0) return;
    if (state === null || state.snapshotAtMs === null) return;
    void store.loadArchivedBriefs(projects.map((p) => p.project_id));
  }, [showArchived, session, store, projectIdsKey, state?.snapshotAtMs]);

  // Fetch AcceptanceBundle when relevant for the active brief.
  const signOffOffered =
    routeBriefId !== null &&
    openCards.some((card) => card.brief_id === routeBriefId && isStage4OfferCard(card));
  const shouldFetchBundle =
    routeBriefId !== null &&
    (signOffOffered ||
      (route.kind === "brief-workspace" && route.stage === "accept") ||
      activeBrief?.stage === "accept" ||
      activeBrief?.stage === "cancelled" ||
      isBriefArchived(activeBrief));

  useEffect(() => {
    setBundle(null);
    if (!shouldFetchBundle || routeBriefId === null) return;
    let cancelled = false;
    void (async () => {
      try {
        const reply = await client.acceptanceBundle(routeBriefId);
        if (!cancelled) setBundle(reply.bundle);
      } catch {
        if (!cancelled) setBundle(null);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, routeBriefId, shouldFetchBundle]);

  // Canonicalize empty/unknown hashes and apply §3 redirection rules once state snapshot is ready.
  useEffect(() => {
    if (session === null || typeof window === "undefined") return;
    const parsed = parseHash(window.location.hash);
    if (parsed.isFallback) {
      navigate({ kind: "inbox", filterBriefId: null }, { replace: true });
      return;
    }
    if (state === null || state.snapshotAtMs === null) return;

    if (route.kind === "new-brief") {
      if (mergedProjectsById[route.projectId] === undefined) {
        setRouteNotice(t("shell.nav.missingRouteNotice"));
        navigate({ kind: "inbox", filterBriefId: null }, { replace: true });
      }
      return;
    }

    if (route.kind === "brief-redirect" || route.kind === "brief-workspace") {
      const project = mergedProjectsById[route.projectId];
      const brief = mergedBriefsById[route.briefId] ?? state.archivedBriefsById?.[route.briefId];
      if (project === undefined || brief === undefined || brief.project_id !== route.projectId) {
        setRouteNotice(t("shell.nav.missingRouteNotice"));
        navigate({ kind: "inbox", filterBriefId: null }, { replace: true });
        return;
      }

      const ticketCount = Object.keys(state.ticketsByBriefId[brief.brief_id] ?? {}).length;
      const effectiveStage = lastReachedStage(brief, {
        hasAcceptanceBundle: bundle !== null && bundle.brief_id === brief.brief_id,
        cards: openCards,
        ticketCount,
      });

      if (route.kind === "brief-redirect") {
        navigate(
          {
            kind: "brief-workspace",
            projectId: route.projectId,
            briefId: route.briefId,
            stage: effectiveStage,
            round: null,
          },
          { replace: true },
        );
        return;
      }

      if (stageIndex(route.stage) > stageIndex(effectiveStage)) {
        navigate(
          {
            kind: "brief-workspace",
            projectId: route.projectId,
            briefId: route.briefId,
            stage: effectiveStage,
            round: null,
          },
          { replace: true },
        );
      }
    }
  }, [session, state, route, mergedProjectsById, bundle, openCards, t]);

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
    (targetProjectId, targetBriefId, targetStage) => {
      if (targetBriefId !== null) {
        navigate({
          kind: "brief-workspace",
          projectId: targetProjectId,
          briefId: targetBriefId,
          stage: targetStage,
          round: null,
        });
      } else {
        navigate({ kind: "new-brief", projectId: targetProjectId });
      }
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
        navigate({ kind: "new-brief", projectId: project.project_id });
      }
    },
    [],
  );

  const handleBriefCreated = useCallback((brief: BriefSummary): void => {
    setLocalBriefs((current) => ({ ...current, [brief.brief_id]: brief }));
  }, []);

  const handleBriefArchivedLocally = useCallback(
    (briefId: string, archivedAtMs?: number): void => {
      store?.markBriefArchivedLocally(briefId, archivedAtMs);
      setLocalBriefs((current) => {
        if (current[briefId] === undefined) return current;
        const next = { ...current };
        delete next[briefId];
        return next;
      });
    },
    [store],
  );

  const handleArchiveBrief = useCallback(
    async (brief: BriefSummary): Promise<void> => {
      const reply = await client.archiveBrief(brief.brief_id);
      handleBriefArchivedLocally(brief.brief_id, reply.archived_at_ms);
    },
    [client, handleBriefArchivedLocally],
  );

  const handleSelectSegment = useCallback(
    (segment: TopbarSegmentId): void => {
      if (segment === "decks") {
        navigate({ kind: "inbox", filterBriefId: null });
        return;
      }
      if (segment === "fleet") {
        navigate({ kind: "fleet" });
        return;
      }
      const targetProjectId =
        selectedProjectFilter ?? routeProjectId ?? projects[0]?.project_id ?? null;
      if (targetProjectId === null) {
        navigate({ kind: "inbox", filterBriefId: null });
        return;
      }
      const firstBrief =
        allBriefs.find((b) => b.project_id === targetProjectId && !isBriefArchived(b)) ??
        allBriefs.find((b) => b.project_id === targetProjectId);
      if (firstBrief !== undefined) {
        navigate({
          kind: "brief-redirect",
          projectId: targetProjectId,
          briefId: firstBrief.brief_id,
        });
      } else {
        navigate({ kind: "new-brief", projectId: targetProjectId });
      }
    },
    [allBriefs, projects, routeProjectId, selectedProjectFilter],
  );

  const visibleBriefsForSwitcher = useMemo(() => {
    const active = allBriefs.filter((b) => !isBriefArchived(b));
    if (!showArchived) return active;
    const byId = new Map<string, BriefSummary>();
    for (const b of allBriefs) byId.set(b.brief_id, b);
    for (const b of Object.values(state?.archivedBriefsById ?? {})) {
      if (!byId.has(b.brief_id)) byId.set(b.brief_id, b);
    }
    return [...byId.values()].sort((a, b) => a.brief_id.localeCompare(b.brief_id));
  }, [allBriefs, showArchived, state]);

  const viewProps: ViewProps & {
    activeBrief?: BriefSummary | undefined;
    onBriefCreated?: (brief: BriefSummary) => void;
    onBriefArchived?: (briefId: string, archivedAtMs?: number) => void;
  } = {
    client,
    session,
    onSessionChange: setSession,
    ...(store === undefined ? {} : { store }),
    state,
    ...(now === undefined ? {} : { now }),
    ...(clipboard === undefined ? {} : { clipboard }),
    projectId: routeProjectId,
    briefId: routeBriefId,
    bundle,
    onInspectCard: handleInspectCard,
    onInjectFeedback: handleInjectFeedback,
    onAbortSession: handleAbortSession,
    warnings: state?.workerWarnings ?? [],
    projects,
    onProjectSaved: handleProjectSaved,
    activeBrief,
    onBriefCreated: handleBriefCreated,
    onBriefArchived: handleBriefArchivedLocally,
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

  const activeProjectForNew =
    selectedProjectFilter ?? routeProjectId ?? projects[0]?.project_id ?? null;

  const activeSegment: TopbarSegmentId =
    route.kind === "inbox"
      ? "decks"
      : route.kind === "fleet" || route.kind === "tokens"
        ? "fleet"
        : "workspace";

  void handleArchiveBrief;

  return (
    <div className="relative min-h-dvh flex flex-col bg-canvas text-ink">
      <div className="silk-backdrop" aria-hidden="true" />
      <div className="grain-layer" aria-hidden="true" />

      <div className="relative z-10 flex min-h-dvh flex-col">
        <Topbar
          connection={state?.connection ?? null}
          activeSegment={activeSegment}
          onSelectSegment={handleSelectSegment}
          projects={projects}
          selectedProjectId={selectedProjectFilter}
          onSelectProjectFilter={setSelectedProjectFilter}
          onNewBrief={() => {
            if (activeProjectForNew !== null) {
              navigate({ kind: "new-brief", projectId: activeProjectForNew });
            }
          }}
          hasProjects={activeProjectForNew !== null}
          openCardCount={openCardCount}
          hasTier2Open={hasTier2Open}
          activeSessionCount={activeSessionCount}
          onOpenCommandPalette={() => setPaletteOpen(true)}
          onOpenTokens={() => navigate({ kind: "tokens" })}
          notifications={notifications}
          username={session.username}
          onLogout={() => void logout()}
        />

        <main
          className="mx-auto w-full max-w-[1600px] min-w-0 flex-1 px-3 py-4 pb-24 md:px-6 md:py-5 md:pb-8"
          data-testid={`pane-${route.kind}`}
        >
          {routeNotice !== null && (
            <div className="mb-4">
              <AlertBanner tone="warning" className="items-center">
                <div className="flex items-center justify-between gap-3">
                  <span>{routeNotice}</span>
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => setRouteNotice(null)}
                  >
                    {t("common.close")}
                  </Button>
                </div>
              </AlertBanner>
            </div>
          )}

          {/* Secondary sub-tabs for Fleet & Nodes */}
          {(route.kind === "fleet" || route.kind === "tokens") && (
            <div
              role="tablist"
              aria-label={t("shell.views.fleet")}
              className="mb-4 inline-flex items-center gap-1 rounded-full border border-border-subtle bg-panel/75 p-1 backdrop-blur-md"
            >
              <button
                type="button"
                role="tab"
                data-testid="fleet-subtab-monitor"
                aria-selected={route.kind === "fleet"}
                onClick={() => navigate({ kind: "fleet" })}
                className={`inline-flex items-center gap-1.5 rounded-full px-3.5 py-1.5 text-xs font-medium transition-colors cursor-pointer ${
                  route.kind === "fleet"
                    ? "bg-elevated text-ink border border-border-strong shadow-xs"
                    : "text-ink-secondary hover:text-ink border border-transparent"
                }`}
              >
                <Activity className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("shell.views.fleetTab")}</span>
              </button>
              <button
                type="button"
                role="tab"
                data-testid="fleet-subtab-tokens"
                aria-selected={route.kind === "tokens"}
                onClick={() => navigate({ kind: "tokens" })}
                className={`inline-flex items-center gap-1.5 rounded-full px-3.5 py-1.5 text-xs font-medium transition-colors cursor-pointer ${
                  route.kind === "tokens"
                    ? "bg-elevated text-ink border border-border-strong shadow-xs"
                    : "text-ink-secondary hover:text-ink border border-transparent"
                }`}
              >
                <KeyRound className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("shell.views.tokens")}</span>
              </button>
            </div>
          )}

          {/* Compact Project / Brief switcher + Show archived for Brief Workspace */}
          {(route.kind === "new-brief" ||
            route.kind === "brief-redirect" ||
            route.kind === "brief-workspace") && (
            <div className="mb-4 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border-subtle bg-panel/70 px-3 py-2 backdrop-blur-md">
              <div className="flex flex-wrap items-center gap-2 min-w-0">
                <label className="sr-only" htmlFor="workspace-brief-switcher">
                  {t("shell.topbar.briefSwitcherAria")}
                </label>
                <select
                  id="workspace-brief-switcher"
                  data-testid="workspace-brief-switcher"
                  value={
                    route.kind === "new-brief"
                      ? `new:${route.projectId}`
                      : `${route.projectId}:${route.briefId}`
                  }
                  onChange={(event) => {
                    const value = event.target.value;
                    if (value.startsWith("new:")) {
                      navigate({ kind: "new-brief", projectId: value.slice(4) });
                      return;
                    }
                    const [pId, bId] = value.split(":");
                    if (pId && bId) {
                      navigate({ kind: "brief-redirect", projectId: pId, briefId: bId });
                    }
                  }}
                  className="h-8 max-w-[320px] rounded-lg border border-border-subtle bg-elevated px-2.5 text-xs font-medium text-ink cursor-pointer"
                >
                  {projects.map((project) => {
                    const pBriefs = visibleBriefsForSwitcher.filter(
                      (b) => b.project_id === project.project_id,
                    );
                    return (
                      <optgroup key={project.project_id} label={project.name}>
                        {pBriefs.map((b) => (
                          <option
                            key={b.brief_id}
                            value={`${project.project_id}:${b.brief_id}`}
                          >
                            {b.requirement.title}
                            {isBriefArchived(b) ? " (archived)" : ""}
                          </option>
                        ))}
                        {!project.is_anonymous && (
                          <option value={`new:${project.project_id}`}>
                            {t("shell.picker.newBriefOption")}
                          </option>
                        )}
                      </optgroup>
                    );
                  })}
                </select>
              </div>

              <label className="inline-flex items-center gap-1.5 text-xs text-ink-secondary cursor-pointer select-none">
                <input
                  type="checkbox"
                  data-testid="workspace-show-archived"
                  checked={showArchived}
                  onChange={(event) => setShowArchived(event.target.checked)}
                  className="rounded border-border-strong"
                />
                <span>{t("shell.topbar.showArchived")}</span>
              </label>
            </div>
          )}

          <RouteView
            route={route}
            view={viewProps}
            projectFilterId={selectedProjectFilter}
          />
        </main>

        {/* Mobile (< 768px) fixed bottom floating navigation */}
        <nav
          aria-label={t("shell.nav.mobileBriefs")}
          data-testid="mobile-bottom-nav"
          className="fixed inset-x-0 bottom-0 z-30 flex items-center justify-around border-t border-border-subtle bg-panel/88 px-2 pt-2 backdrop-blur-xl md:hidden"
          style={{ paddingBottom: "max(12px, env(safe-area-inset-bottom))" }}
        >
          {(
            [
              { id: "decks", label: t("shell.views.inbox"), icon: Layers, count: openCardCount },
              { id: "workspace", label: t("shell.views.workspace"), icon: FolderKanban },
              {
                id: "fleet",
                label: t("shell.views.fleet"),
                icon: Activity,
                count: activeSessionCount,
              },
            ] as const
          ).map(({ id, label, icon: Icon, ...rest }) => {
            const active = activeSegment === id;
            const count = "count" in rest ? rest.count : 0;
            return (
              <button
                key={id}
                type="button"
                data-testid={`mobile-nav-${id}`}
                aria-current={active ? "page" : undefined}
                onClick={() => handleSelectSegment(id)}
                className={`relative inline-flex min-h-[44px] min-w-[72px] flex-col items-center justify-center gap-0.5 rounded-xl px-3 py-1 text-[11px] font-medium transition-colors cursor-pointer ${
                  active ? "text-accent bg-accent-soft/70" : "text-ink-secondary"
                }`}
              >
                <Icon className="size-4.5" strokeWidth={1.75} aria-hidden="true" />
                <span className="truncate">{label}</span>
                {count > 0 && (
                  <span className="absolute top-1 right-2 inline-flex min-w-[16px] items-center justify-center rounded-full bg-elevated px-1 font-mono-tabular text-[10px] leading-tight text-ink border border-border-subtle">
                    {count}
                  </span>
                )}
              </button>
            );
          })}
        </nav>
      </div>

      <CommandPalette
        open={paletteOpen}
        onClose={() => setPaletteOpen(false)}
        onSelectPane={(targetPane: ShellPaneId) => {
          if (targetPane === "inbox") navigate({ kind: "inbox", filterBriefId: null });
          else if (targetPane === "fleet") navigate({ kind: "fleet" });
          else navigate({ kind: "tokens" });
        }}
        projects={projects}
        onSelectProject={(nextProjectId) => {
          const firstBrief = allBriefs.find((b) => b.project_id === nextProjectId);
          if (firstBrief !== undefined) {
            navigate({
              kind: "brief-redirect",
              projectId: nextProjectId,
              briefId: firstBrief.brief_id,
            });
          } else {
            navigate({ kind: "new-brief", projectId: nextProjectId });
          }
        }}
        briefs={allBriefs}
        onSelectBrief={(brief) => {
          navigate({
            kind: "brief-redirect",
            projectId: brief.project_id,
            briefId: brief.brief_id,
          });
        }}
        hasActiveProject={activeProjectForNew !== null}
        onNewBrief={() => {
          if (activeProjectForNew !== null) {
            navigate({ kind: "new-brief", projectId: activeProjectForNew });
          }
        }}
        onToggleSidebar={() => handleSelectSegment("decks")}
      />
    </div>
  );
}

/** Route view switcher. */
function RouteView({
  route,
  view,
  projectFilterId,
}: {
  route: Route;
  view: ViewProps & {
    activeBrief?: BriefSummary | undefined;
    onBriefCreated?: (brief: BriefSummary) => void;
    onBriefArchived?: (briefId: string, archivedAtMs?: number) => void;
  };
  projectFilterId: string | null;
}): ReactElement {
  const { t } = useTranslation();
  const { client, session, state, store, now, clipboard, projectId, briefId, bundle } = view;

  if (route.kind === "tokens") {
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

  switch (route.kind) {
    case "inbox":
      return (
        <AttentionInbox
          state={state}
          client={client}
          onInspectCard={view.onInspectCard}
          projectFilterId={projectFilterId}
          {...(now === undefined ? {} : { now })}
        />
      );
    case "fleet":
      return (
        <FleetMonitor
          state={state}
          warnings={view.warnings}
          onInjectFeedback={view.onInjectFeedback}
          onAbortSession={view.onAbortSession}
          highlightSessionId={route.sessionId ?? null}
          {...(now === undefined ? {} : { now })}
        />
      );
    case "new-brief": {
      const targetProject = view.projects.find((p) => p.project_id === route.projectId);
      if (targetProject?.is_anonymous) {
        return (
          <AlertBanner
            tone="warning"
            liveRole="alert"
            data-testid="anonymous-project-new-brief-blocked"
          >
            {t("fleet.anonymousProjectBlocked")}
          </AlertBanner>
        );
      }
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
        <BriefWorkspace
          key={`${projectId}:new`}
          client={client}
          store={store}
          projectId={projectId}
          briefId={null}
          stage="discuss"
          bundle={bundle}
          {...(view.onBriefCreated === undefined ? {} : { onBriefCreated: view.onBriefCreated })}
          {...(now === undefined ? {} : { now })}
        />
      );
    }
    case "brief-redirect":
    case "brief-workspace": {
      const stage = route.kind === "brief-workspace" ? route.stage : "specify";
      const round = route.kind === "brief-workspace" ? route.round : null;
      return store === undefined || projectId === null ? (
        <Card className="py-6 text-sm text-ink-secondary">{t("spec.needStore")}</Card>
      ) : (
        <BriefWorkspace
          key={`${projectId}:${briefId ?? "none"}`}
          client={client}
          store={store}
          projectId={projectId}
          briefId={briefId}
          stage={stage}
          round={round}
          bundle={bundle}
          briefOverride={view.activeBrief}
          {...(view.onBriefArchived === undefined ? {} : { onBriefArchived: view.onBriefArchived })}
          {...(now === undefined ? {} : { now })}
        />
      );
    }
  }
}
