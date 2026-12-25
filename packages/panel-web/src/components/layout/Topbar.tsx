import {
  Activity,
  Bell,
  BellOff,
  Command,
  FolderKanban,
  KeyRound,
  Layers,
  LogOut,
  MoreHorizontal,
  Plus,
  Radar,
  Volume2,
  VolumeX,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { ProjectResponse } from "../../api/hub_rest";
import type { ConnectionState } from "../../api/sse_store";
import type { UseBrowserNotificationsResult } from "../../lib/browser_notifications";
import { connectionLabel } from "../../lib/enum_labels";
import { StatusDot, type StatusDotTone } from "../ui";
import { LocaleToggle } from "./LocaleToggle";
import { ThemePresetCycleButton, ThemeToggle } from "./ThemeToggle";

export type TopbarSegmentId = "decks" | "workspace" | "fleet";

export interface TopbarProps {
  connection: ConnectionState | null;
  activeSegment: TopbarSegmentId;
  onSelectSegment: (segment: TopbarSegmentId) => void;
  projects: readonly ProjectResponse[];
  selectedProjectId: string | null;
  onSelectProjectFilter: (projectId: string | null) => void;
  onNewBrief: () => void;
  hasProjects: boolean;
  openCardCount: number;
  hasTier2Open: boolean;
  activeSessionCount: number;
  onOpenCommandPalette: () => void;
  onOpenTokens: () => void;
  notifications?: UseBrowserNotificationsResult;
  username: string;
  onLogout: () => void;
}

const CONNECTION_TONE: Record<ConnectionState, StatusDotTone> = {
  live: "success",
  connecting: "info",
  reconnecting: "warning",
  idle: "neutral",
};

/**
 * Floating translucent Topbar hosting:
 * - Left: ADeck brand mark + project filter pill + `+ New Brief`
 * - Center (desktop): liquid sliding 3-segment capsule (`#seg-indicator`)
 * - Right: `Cmd+K`, surface theme preset toggle, compact settings menu, and SSE status capsule
 *
 * Intentionally omits any "Undo" button (no backend undo API for resolved cards).
 */
export function Topbar({
  connection,
  activeSegment,
  onSelectSegment,
  projects,
  selectedProjectId,
  onSelectProjectFilter,
  onNewBrief,
  hasProjects,
  openCardCount,
  hasTier2Open,
  activeSessionCount,
  onOpenCommandPalette,
  onOpenTokens,
  notifications,
  username,
  onLogout,
}: TopbarProps): ReactElement {
  const { t, i18n } = useTranslation();
  const [menuOpen, setMenuOpen] = useState(false);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const segContainerRef = useRef<HTMLDivElement | null>(null);
  const segRefs = useRef<Record<TopbarSegmentId, HTMLButtonElement | null>>({
    decks: null,
    workspace: null,
    fleet: null,
  });
  const [indicator, setIndicator] = useState<{ left: number; width: number }>({
    left: 0,
    width: 0,
  });

  const measureIndicator = useCallback(() => {
    const activeEl = segRefs.current[activeSegment];
    if (activeEl === null) return;
    setIndicator({
      left: activeEl.offsetLeft,
      width: activeEl.offsetWidth,
    });
  }, [activeSegment]);

  useLayoutEffect(() => {
    measureIndicator();
  }, [measureIndicator, i18n.language, openCardCount, activeSessionCount]);

  useEffect(() => {
    const onResize = (): void => measureIndicator();
    window.addEventListener("resize", onResize);
    const container = segContainerRef.current;
    let observer: ResizeObserver | null = null;
    if (container !== null && typeof ResizeObserver === "function") {
      observer = new ResizeObserver(measureIndicator);
      observer.observe(container);
    }
    return () => {
      window.removeEventListener("resize", onResize);
      observer?.disconnect();
    };
  }, [measureIndicator]);

  useEffect(() => {
    if (!menuOpen) return;
    const onPointerDown = (event: PointerEvent): void => {
      if (menuRef.current !== null && !menuRef.current.contains(event.target as Node)) {
        setMenuOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === "Escape") setMenuOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [menuOpen]);

  const segments: readonly {
    id: TopbarSegmentId;
    label: string;
    icon: typeof Layers;
    badge?: number;
    badgeTone?: "grant" | "neutral";
  }[] = [
    {
      id: "decks",
      label: t("shell.views.inbox"),
      icon: Layers,
      ...(openCardCount > 0
        ? { badge: openCardCount, badgeTone: hasTier2Open ? "grant" : "neutral" }
        : {}),
    },
    {
      id: "workspace",
      label: t("shell.views.workspace"),
      icon: FolderKanban,
    },
    {
      id: "fleet",
      label: t("shell.views.fleet"),
      icon: Activity,
      ...(activeSessionCount > 0 ? { badge: activeSessionCount, badgeTone: "neutral" } : {}),
    },
  ];

  return (
    <header
      data-testid="workbench-topbar"
      className="sticky top-0 z-30 flex h-14 items-center justify-between gap-2 border-b border-border-subtle bg-panel/75 px-3 backdrop-blur-xl md:px-5"
    >
      {/* Left: Brand mark + Project filter pill + +New Brief */}
      <div className="flex min-w-0 items-center gap-2 shrink-0">
        <button
          type="button"
          onClick={() => onSelectSegment("decks")}
          className="inline-flex items-center gap-2 rounded-full pr-2 text-ink hover:opacity-90 cursor-pointer shrink-0"
        >
          <span className="relative flex size-7 items-center justify-center rounded-lg border border-accent-border bg-accent-soft text-accent">
            <Radar className="size-4" strokeWidth={1.75} aria-hidden="true" />
            {connection !== null && (
              <span className="absolute -right-0.5 -bottom-0.5 rounded-full bg-panel p-0.5 sm:hidden">
                <StatusDot
                  tone={CONNECTION_TONE[connection]}
                  pulse={connection === "live" || connection === "reconnecting"}
                />
              </span>
            )}
          </span>
          <span className="text-sm font-semibold tracking-tight">{t("shell.brand")}</span>
        </button>

        {projects.length > 0 && (
          <div className="hidden lg:flex items-center">
            <label className="sr-only" htmlFor="topbar-project-filter">
              {t("shell.topbar.projectFilterAria")}
            </label>
            <select
              id="topbar-project-filter"
              data-testid="topbar-project-filter"
              value={selectedProjectId ?? ""}
              onChange={(event) => onSelectProjectFilter(event.target.value || null)}
              className="h-8 max-w-[168px] rounded-full border border-border-subtle bg-elevated/80 px-3 pr-7 text-xs font-medium text-ink focus:outline-none focus-visible:outline-2 focus-visible:outline-accent cursor-pointer"
            >
              <option value="">{t("shell.topbar.allProjects")}</option>
              {projects.map((project) => (
                <option key={project.project_id} value={project.project_id}>
                  {project.name}
                </option>
              ))}
            </select>
          </div>
        )}

        <button
          type="button"
          data-testid="topbar-new-brief"
          onClick={onNewBrief}
          disabled={!hasProjects}
          title={t("shell.nav.newBrief")}
          className="inline-flex h-8 min-w-8 items-center justify-center gap-1 rounded-full border border-accent-border bg-accent-soft px-2.5 text-xs font-medium text-accent transition-colors hover:bg-accent/20 disabled:opacity-45 disabled:cursor-not-allowed cursor-pointer whitespace-nowrap"
        >
          <Plus className="size-3.5 shrink-0" strokeWidth={2} aria-hidden="true" />
          <span className="hidden sm:inline">{t("shell.nav.newBrief")}</span>
        </button>
      </div>

      {/* Center (Desktop): Liquid sliding 3-segment capsule */}
      <nav
        aria-label={t("shell.viewsNavLabel")}
        className="hidden md:flex items-center justify-center min-w-0"
      >
        <div
          ref={segContainerRef}
          className="relative inline-flex items-center rounded-full border border-border-subtle bg-well/80 p-1 backdrop-blur-md"
        >
          <span
            id="seg-indicator"
            aria-hidden="true"
            className="pointer-events-none absolute top-1 bottom-1 rounded-full border border-border-strong bg-elevated shadow-xs transition-[transform,width] duration-300 ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:transition-none"
            style={{
              transform: `translateX(${indicator.left}px)`,
              width: indicator.width > 0 ? `${indicator.width}px` : undefined,
              opacity: indicator.width > 0 ? 1 : 0,
            }}
          />
          {segments.map(({ id, label, icon: Icon, badge, badgeTone }) => {
            const active = activeSegment === id;
            return (
              <button
                key={id}
                ref={(el) => {
                  segRefs.current[id] = el;
                }}
                type="button"
                data-testid={`nav-seg-${id}`}
                aria-current={active ? "page" : undefined}
                onClick={() => onSelectSegment(id)}
                className={`relative z-10 inline-flex h-8 items-center gap-1.5 rounded-full px-3.5 text-xs font-medium whitespace-nowrap transition-colors cursor-pointer ${
                  active ? "text-ink" : "text-ink-secondary hover:text-ink"
                }`}
              >
                <Icon className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                <span>{label}</span>
                {badge !== undefined && (
                  <span
                    className={`ml-0.5 inline-flex min-w-[18px] items-center justify-center rounded-full px-1.5 py-0.5 font-mono-tabular text-[11px] leading-none font-semibold ${
                      badgeTone === "grant"
                        ? "bg-[var(--c-grant)]/20 text-[var(--c-grant)]"
                        : "bg-panel text-ink-secondary"
                    }`}
                  >
                    {badge}
                  </span>
                )}
              </button>
            );
          })}
        </div>
      </nav>

      {/* Right: Cmd+K, Theme preset cycle, Compact menu, SSE status capsule */}
      <div className="flex shrink-0 items-center gap-1.5 md:gap-2">
        <button
          type="button"
          data-testid="command-palette-trigger"
          onClick={onOpenCommandPalette}
          title={t("shell.openCommandPalette")}
          className="hidden md:inline-flex h-8 items-center gap-1.5 rounded-full border border-border-subtle bg-elevated/80 px-2.5 text-xs text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer whitespace-nowrap"
        >
          <Command className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          <kbd className="font-mono-tabular text-2xs text-ink-secondary">⌘K</kbd>
        </button>

        <ThemePresetCycleButton />

        <div ref={menuRef} className="relative">
          <button
            type="button"
            data-testid="topbar-menu-trigger"
            aria-expanded={menuOpen}
            aria-haspopup="menu"
            aria-label={t("shell.topbar.menuAria")}
            onClick={() => setMenuOpen((prev) => !prev)}
            className="inline-flex size-8 items-center justify-center rounded-full border border-border-subtle bg-elevated/80 text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
          >
            <MoreHorizontal className="size-4" strokeWidth={1.75} aria-hidden="true" />
          </button>

          {menuOpen && (
            <div
              role="menu"
              data-testid="topbar-menu-popover"
              className="absolute right-0 mt-2 w-64 rounded-xl border border-border-strong bg-panel/95 p-3 shadow-elevated backdrop-blur-xl z-50 space-y-3"
            >
              <div className="flex items-center justify-between border-b border-border-subtle pb-2">
                <span className="truncate text-xs font-medium text-ink-secondary">
                  {t("shell.signedInAs")}:{" "}
                  <strong className="text-ink">{username}</strong>
                </span>
                <LocaleToggle compact />
              </div>

              <ThemeToggle showPresets />

              <div className="space-y-1 border-t border-border-subtle pt-2">
                {notifications !== undefined && (
                  <button
                    type="button"
                    role="menuitemcheckbox"
                    aria-checked={notifications.soundEnabled}
                    data-testid="menu-toggle-sound"
                    onClick={() => notifications.toggleSound()}
                    className="flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink cursor-pointer"
                  >
                    <span className="flex items-center gap-2 min-w-0">
                      {notifications.soundEnabled ? (
                        <Volume2 className="size-3.5 shrink-0 text-accent" strokeWidth={1.75} aria-hidden="true" />
                      ) : (
                        <VolumeX className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                      )}
                      <span className="truncate">{t("shell.notifications.soundLabel")}</span>
                    </span>
                    <span className="shrink-0 font-mono-tabular text-[11px] text-ink-muted">
                      {notifications.soundEnabled
                        ? t("shell.notifications.stateOn")
                        : t("shell.notifications.stateOff")}
                    </span>
                  </button>
                )}
                {notifications !== undefined && notifications.supported && (
                  <button
                    type="button"
                    role="menuitemcheckbox"
                    aria-checked={notifications.enabled}
                    data-testid="menu-toggle-notifications"
                    disabled={notifications.permission === "denied"}
                    onClick={() => void notifications.toggle()}
                    className="flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                  >
                    <span className="flex items-center gap-2 min-w-0">
                      {notifications.enabled ? (
                        <Bell className="size-3.5 shrink-0 text-accent" strokeWidth={1.75} aria-hidden="true" />
                      ) : (
                        <BellOff className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                      )}
                      <span className="truncate">{t("shell.notifications.menuLabel")}</span>
                    </span>
                    <span className="shrink-0 font-mono-tabular text-[11px] text-ink-muted">
                      {notifications.permission === "denied"
                        ? t("shell.notifications.stateBlocked")
                        : notifications.enabled
                          ? t("shell.notifications.stateOn")
                          : t("shell.notifications.stateOff")}
                    </span>
                  </button>
                )}
                <button
                  type="button"
                  role="menuitem"
                  data-testid="menu-open-tokens"
                  onClick={() => {
                    setMenuOpen(false);
                    onOpenTokens();
                  }}
                  className="flex w-full items-center gap-2 rounded-lg px-2.5 py-2 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink cursor-pointer"
                >
                  <KeyRound className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                  <span>{t("shell.views.tokens")}</span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  data-testid="menu-logout"
                  onClick={() => {
                    setMenuOpen(false);
                    onLogout();
                  }}
                  className="flex w-full items-center gap-2 rounded-lg px-2.5 py-2 text-xs font-medium text-danger hover:bg-danger-bg cursor-pointer"
                >
                  <LogOut className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
                  <span>{t("shell.logout")}</span>
                </button>
              </div>
            </div>
          )}
        </div>

        {connection !== null && (
          <div className="hidden sm:inline-flex h-8 items-center gap-1.5 rounded-full border border-border-subtle bg-elevated/80 px-2.5 text-xs font-medium text-ink-secondary whitespace-nowrap">
            <StatusDot
              tone={CONNECTION_TONE[connection]}
              pulse={connection === "live" || connection === "reconnecting"}
            />
            <span className="sr-only">{t("shell.liveUpdates")} </span>
            <span data-testid="connection" className="font-mono-tabular text-ink">
              {connectionLabel(connection, t)}
            </span>
          </div>
        )}
      </div>
    </header>
  );
}
