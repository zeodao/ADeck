import type { ImplementFlowLedgerSnapshot, WorkflowStage } from "../../api/client";
import type { BriefSummary, ProjectResponse } from "../../api/hub_rest";
import {
  Activity,
  Archive,
  ChevronDown,
  ChevronRight,
  FolderGit2,
  FolderTree,
  Inbox,
  KeyRound,
  LogOut,
  PanelLeftClose,
  PanelLeftOpen,
  Plus,
  Radar,
  X,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { KeyboardEvent, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { isBriefArchivable } from "../../lib/brief_archive";
import { navigate, serializeRoute, type Route } from "../../lib/router";
import { ArchiveBriefDialog, Badge, type BadgeTone, StatusDot } from "../ui";
import { LocaleToggle } from "./LocaleToggle";
import { ThemeToggle } from "./ThemeToggle";

export type ShellPaneId = "inbox" | "fleet" | "tokens";

export interface SidebarProps {
  route: Route;
  projects: readonly ProjectResponse[];
  briefs: readonly BriefSummary[];
  openCardsByBriefId: Readonly<Record<string, number>>;
  openCardCount: number;
  hasTier2Open: boolean;
  activeSessionCount: number;
  collapsed: boolean;
  onToggleCollapse: () => void;
  username: string;
  onLogout: () => void;
  implementFlowLedgersByBriefId?: Readonly<Record<string, ImplementFlowLedgerSnapshot>>;
  onArchiveBrief?: (brief: BriefSummary) => Promise<void>;
}

const GLOBAL_NAV_ITEMS: readonly {
  id: ShellPaneId;
  labelKey: "shell.views.inbox" | "shell.views.fleet" | "shell.views.tokens";
  icon: typeof Inbox;
  route: Route;
}[] = [
  { id: "inbox", labelKey: "shell.views.inbox", icon: Inbox, route: { kind: "inbox", filterBriefId: null } },
  { id: "fleet", labelKey: "shell.views.fleet", icon: Activity, route: { kind: "fleet" } },
  { id: "tokens", labelKey: "shell.views.tokens", icon: KeyRound, route: { kind: "tokens" } },
];

const STAGE_BADGE_TONE: Record<WorkflowStage, BadgeTone> = {
  discuss: "neutral",
  specify: "accent",
  implement: "info",
  accept: "success",
  cancelled: "danger",
};

const STAGE_LABEL_KEY: Record<
  WorkflowStage,
  | "shell.stages.discuss"
  | "shell.stages.specify"
  | "shell.stages.implement"
  | "shell.stages.accept"
  | "shell.stages.cancelled"
> = {
  discuss: "shell.stages.discuss",
  specify: "shell.stages.specify",
  implement: "shell.stages.implement",
  accept: "shell.stages.accept",
  cancelled: "shell.stages.cancelled",
};

interface ProjectBriefTreeProps {
  projects: readonly ProjectResponse[];
  briefs: readonly BriefSummary[];
  openCardsByBriefId: Readonly<Record<string, number>>;
  implementFlowLedgersByBriefId?: Readonly<Record<string, ImplementFlowLedgerSnapshot>>;
  activeProjectId: string | null;
  activeBriefId: string | null;
  onAfterSelect?: () => void;
  onRequestArchive?: (brief: BriefSummary) => void;
}

function ProjectBriefTree({
  projects,
  briefs,
  openCardsByBriefId,
  implementFlowLedgersByBriefId,
  activeProjectId,
  activeBriefId,
  onAfterSelect,
  onRequestArchive,
}: ProjectBriefTreeProps): ReactElement {
  const { t } = useTranslation();
  const [collapsedProjects, setCollapsedProjects] = useState<ReadonlySet<string>>(() => new Set());
  const treeRef = useRef<HTMLDivElement | null>(null);

  if (projects.length === 0) {
    return (
      <div
        data-testid="sidebar-empty-projects"
        className="rounded-lg border border-border-subtle bg-elevated/60 p-3 text-xs space-y-2"
      >
        <div className="font-medium text-ink">{t("shell.nav.noProjectsTitle")}</div>
        <p className="text-ink-muted m-0 leading-relaxed">{t("shell.nav.noProjectsHint")}</p>
        <button
          type="button"
          onClick={() => {
            navigate({ kind: "tokens" });
            onAfterSelect?.();
          }}
          className="inline-flex items-center gap-1.5 rounded-md border border-accent-border bg-accent-soft px-2.5 py-1 text-xs font-medium text-accent hover:bg-accent/15 cursor-pointer"
        >
          <KeyRound className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("shell.nav.goToTokens")}</span>
        </button>
      </div>
    );
  }

  function toggleProject(projectId: string): void {
    setCollapsedProjects((current) => {
      const next = new Set(current);
      if (next.has(projectId)) {
        next.delete(projectId);
      } else {
        next.add(projectId);
      }
      return next;
    });
  }

  function handleTreeKeyDown(event: KeyboardEvent<HTMLDivElement>): void {
    const container = treeRef.current;
    if (container === null) return;
    const target = event.target as HTMLElement | null;
    if (target === null) return;

    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      const items = Array.from(
        container.querySelectorAll<HTMLElement>("[data-tree-item='true']"),
      );
      const index = items.indexOf(target);
      if (index === -1) return;
      event.preventDefault();
      const nextIndex =
        event.key === "ArrowDown"
          ? Math.min(index + 1, items.length - 1)
          : Math.max(index - 1, 0);
      items[nextIndex]?.focus();
      return;
    }

    const projectId = target.dataset.projectToggle;
    if (projectId !== undefined) {
      const isExpanded = !collapsedProjects.has(projectId);
      if (event.key === "ArrowRight" && !isExpanded) {
        event.preventDefault();
        toggleProject(projectId);
      } else if (event.key === "ArrowLeft" && isExpanded) {
        event.preventDefault();
        toggleProject(projectId);
      }
    }
  }

  return (
    <nav
      ref={treeRef}
      aria-label={t("shell.nav.briefsTreeLabel")}
      data-testid="project-brief-tree"
      onKeyDown={handleTreeKeyDown}
      className="space-y-1"
    >
      <div className="px-2 pb-1 text-2xs font-semibold uppercase tracking-wider text-ink-muted">
        {t("shell.nav.briefsTreeLabel")}
      </div>
      <ul className="m-0 list-none space-y-1 p-0">
        {projects.map((project) => {
          const isExpanded = !collapsedProjects.has(project.project_id);
          const projectBriefs = briefs.filter((b) => b.project_id === project.project_id);
          const isActiveProject = activeProjectId === project.project_id;

          return (
            <li key={project.project_id} className="space-y-0.5">
              <div
                className={`flex items-center gap-1 rounded-lg px-1.5 py-1 text-xs ${
                  isActiveProject && activeBriefId === null
                    ? "bg-accent-soft/60 text-ink"
                    : "text-ink-secondary"
                }`}
              >
                <button
                  type="button"
                  data-tree-item="true"
                  data-project-toggle={project.project_id}
                  aria-expanded={isExpanded}
                  onClick={() => toggleProject(project.project_id)}
                  className="flex min-w-0 flex-1 items-center gap-1.5 rounded-md px-1 py-0.5 text-left font-medium hover:bg-elevated hover:text-ink cursor-pointer"
                >
                  {isExpanded ? (
                    <ChevronDown className="size-3.5 shrink-0 text-ink-muted" aria-hidden="true" />
                  ) : (
                    <ChevronRight className="size-3.5 shrink-0 text-ink-muted" aria-hidden="true" />
                  )}
                  <FolderGit2 className="size-3.5 shrink-0 text-ink-muted" aria-hidden="true" />
                  <span
                    className="truncate"
                    title={project.is_anonymous ? t("inbox.anonymousProject") : project.name}
                  >
                    {project.is_anonymous ? t("inbox.anonymousProject") : project.name}
                  </span>
                </button>
                {!project.is_anonymous && (
                  <a
                    href={serializeRoute({ kind: "new-brief", projectId: project.project_id })}
                    data-tree-item="true"
                    data-testid={`new-brief-link-${project.project_id}`}
                    aria-label={`${t("shell.nav.newBrief")} (${project.name})`}
                    title={t("shell.nav.newBrief")}
                    onClick={(event) => {
                      event.preventDefault();
                      navigate({ kind: "new-brief", projectId: project.project_id });
                      onAfterSelect?.();
                    }}
                    className="inline-flex size-6 shrink-0 items-center justify-center rounded-md text-ink-muted hover:bg-elevated hover:text-accent"
                  >
                    <Plus className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                  </a>
                )}
              </div>

              {isExpanded && (
                <ul className="m-0 list-none space-y-0.5 pl-4 pr-0.5 pt-0.5">
                  {projectBriefs.length === 0 ? (
                    <li className="px-2 py-1 text-2xs text-ink-muted">
                      {t("shell.nav.noBriefsInProject")}
                    </li>
                  ) : (
                    projectBriefs.map((brief) => {
                      const isCurrent = activeBriefId === brief.brief_id;
                      const cardCount = openCardsByBriefId[brief.brief_id] ?? 0;
                      const briefStage: WorkflowStage = brief.stage ?? "discuss";
                      const href = serializeRoute({
                        kind: "brief-redirect",
                        projectId: project.project_id,
                        briefId: brief.brief_id,
                      });

                      const ledger = implementFlowLedgersByBriefId?.[brief.brief_id];
                      const canArchive =
                        onRequestArchive !== undefined &&
                        isBriefArchivable(brief, cardCount, ledger);

                      return (
                        <li key={brief.brief_id} className="group flex items-center gap-1">
                          <a
                            href={href}
                            data-tree-item="true"
                            data-testid={`brief-tree-item-${brief.brief_id}`}
                            aria-current={isCurrent ? "page" : undefined}
                            onClick={(event) => {
                              event.preventDefault();
                              navigate({
                                kind: "brief-redirect",
                                projectId: project.project_id,
                                briefId: brief.brief_id,
                              });
                              onAfterSelect?.();
                            }}
                            className={`flex min-w-0 flex-1 items-center justify-between gap-1.5 rounded-lg border px-2 py-1.5 text-xs transition-colors ${
                              isCurrent
                                ? "border-accent-border bg-accent-soft text-ink font-medium"
                                : "border-transparent text-ink-secondary hover:bg-elevated hover:text-ink"
                            }`}
                          >
                            <span
                              className="min-w-0 flex-1 truncate"
                              title={brief.requirement.title}
                            >
                              {brief.requirement.title}
                            </span>
                            <span className="flex shrink-0 items-center gap-1">
                              <Badge
                                tone={STAGE_BADGE_TONE[briefStage]}
                                className="px-1.5 py-0 text-2xs"
                              >
                                {t(STAGE_LABEL_KEY[briefStage])}
                              </Badge>
                              {cardCount > 0 && (
                                <span
                                  aria-label={t("shell.nav.openCardsAria", { count: cardCount })}
                                  data-testid={`brief-open-cards-${brief.brief_id}`}
                                  className="font-mono-tabular inline-flex min-w-[18px] items-center justify-center rounded-full bg-accent px-1 py-0 text-2xs font-semibold leading-4 text-accent-fg"
                                >
                                  {cardCount}
                                </span>
                              )}
                            </span>
                          </a>
                          {canArchive && (
                            <button
                              type="button"
                              data-testid={`archive-brief-${brief.brief_id}`}
                              aria-label={`${t("shell.nav.archiveBrief")} (${brief.requirement.title})`}
                              title={t("shell.nav.archiveBrief")}
                              onClick={() => onRequestArchive(brief)}
                              className="inline-flex size-6 shrink-0 items-center justify-center rounded-md text-ink-muted opacity-0 group-hover:opacity-100 focus-visible:opacity-100 hover:bg-elevated hover:text-ink cursor-pointer transition-opacity"
                            >
                              <Archive className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                            </button>
                          )}
                        </li>
                      );
                    })
                  )}
                </ul>
              )}
            </li>
          );
        })}
      </ul>
    </nav>
  );
}

/**
 * Precision Mission Control navigation rail:
 * - Desktop (`>= 768px`): collapsible left sidebar (`248px` expanded / `64px` icon rail) with
 *   global views (Inbox, Fleet, Tokens), Project -> Brief tree, and footer controls.
 * - Mobile (`< 768px`): fixed bottom 4-tab bar (Inbox, Fleet, Tokens, Briefs) + native `<dialog>`
 *   drawer hosting the Project -> Brief tree.
 */
export function Sidebar({
  route,
  projects,
  briefs,
  openCardsByBriefId,
  openCardCount,
  hasTier2Open,
  activeSessionCount,
  collapsed,
  onToggleCollapse,
  username,
  onLogout,
  implementFlowLedgersByBriefId,
  onArchiveBrief,
}: SidebarProps): ReactElement {
  const { t } = useTranslation();
  const [archiveTarget, setArchiveTarget] = useState<BriefSummary | null>(null);
  const [archiving, setArchiving] = useState(false);

  async function confirmArchive(): Promise<void> {
    if (archiveTarget === null || onArchiveBrief === undefined) return;
    setArchiving(true);
    try {
      await onArchiveBrief(archiveTarget);
      setArchiveTarget(null);
    } finally {
      setArchiving(false);
    }
  }
  const [drawerOpen, setDrawerOpen] = useState(false);
  const drawerRef = useRef<HTMLDialogElement | null>(null);
  const pressedOutsideRef = useRef(false);

  const activeProjectId =
    route.kind === "new-brief" ||
    route.kind === "brief-redirect" ||
    route.kind === "brief-workspace"
      ? route.projectId
      : null;
  const activeBriefId =
    route.kind === "brief-redirect" || route.kind === "brief-workspace" ? route.briefId : null;
  const activeGlobalPane: ShellPaneId | null =
    route.kind === "inbox" || route.kind === "fleet" || route.kind === "tokens"
      ? route.kind
      : null;

  useEffect(() => {
    const dialog = drawerRef.current;
    if (dialog === null) return;
    if (drawerOpen) {
      if (!dialog.open) {
        if (typeof dialog.showModal === "function") {
          dialog.showModal();
        } else {
          dialog.setAttribute("open", "");
        }
      }
    } else if (dialog.open) {
      if (typeof dialog.close === "function") {
        dialog.close();
      } else {
        dialog.removeAttribute("open");
      }
      dialog.returnValue = "";
    }
  }, [drawerOpen]);

  useEffect(() => {
    const dialog = drawerRef.current;
    if (dialog === null) return;
    const handleClose = (): void => {
      dialog.returnValue = "";
      if (!dialog.open && drawerOpen) setDrawerOpen(false);
    };
    const handleCancel = (): void => {
      setDrawerOpen(false);
    };
    dialog.addEventListener("close", handleClose);
    dialog.addEventListener("cancel", handleCancel);
    return () => {
      dialog.removeEventListener("close", handleClose);
      dialog.removeEventListener("cancel", handleCancel);
    };
  }, [drawerOpen]);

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
    <aside
      data-testid="workbench-sidebar"
      data-collapsed={collapsed ? "true" : "false"}
      className={`contents md:sticky md:top-0 md:flex md:h-dvh md:shrink-0 md:flex-col md:border-r md:border-border-subtle md:bg-panel motion-safe:md:transition-[width] motion-safe:md:duration-200 ${
        collapsed ? "md:w-[64px]" : "md:w-[248px]"
      }`}
    >
      {/* Desktop brand header & collapse trigger */}
      <div
        className={`hidden md:flex h-14 shrink-0 items-center border-b border-border-subtle px-3 ${
          collapsed ? "justify-center" : "justify-between"
        }`}
      >
        {!collapsed && (
          <div className="flex items-center gap-2 min-w-0">
            <span className="flex size-7 shrink-0 items-center justify-center rounded-lg bg-accent-soft text-accent border border-accent-border">
              <Radar className="size-4" strokeWidth={1.75} aria-hidden="true" />
            </span>
            <div className="min-w-0">
              <div className="text-sm font-semibold tracking-tight text-ink leading-none">
                {t("shell.brand")}
              </div>
              <div className="mt-0.5 truncate text-xs text-ink-muted leading-none">
                {t("shell.brandSubtitle")}
              </div>
            </div>
          </div>
        )}
        <button
          type="button"
          onClick={onToggleCollapse}
          aria-label={collapsed ? t("shell.expandSidebar") : t("shell.collapseSidebar")}
          title={collapsed ? t("shell.expandSidebar") : t("shell.collapseSidebar")}
          data-testid="sidebar-collapse-toggle"
          className="inline-flex size-8 p-0 shrink-0 items-center justify-center rounded-lg border border-transparent text-ink-secondary hover:bg-elevated hover:border-border-subtle hover:text-ink cursor-pointer"
        >
          {collapsed ? (
            <PanelLeftOpen className="size-4" strokeWidth={1.75} aria-hidden="true" />
          ) : (
            <PanelLeftClose className="size-4" strokeWidth={1.75} aria-hidden="true" />
          )}
        </button>
      </div>

      {/* Global views nav: bottom 4-tab bar on mobile, top rail on desktop */}
      <div className="md:flex md:flex-1 md:flex-col md:overflow-y-auto md:p-2 md:gap-3">
        <nav
          aria-label={t("shell.viewsNavLabel")}
          className="fixed inset-x-0 bottom-0 z-40 grid grid-cols-4 border-t border-border-subtle bg-panel/95 backdrop-blur-md pb-[env(safe-area-inset-bottom)] md:static md:inset-auto md:z-auto md:flex md:flex-col md:gap-1 md:border-t-0 md:bg-transparent md:backdrop-blur-none md:p-0"
        >
          {GLOBAL_NAV_ITEMS.map(({ id, labelKey, icon: Icon, route: targetRoute }) => {
            const active = activeGlobalPane === id;
            const label = t(labelKey);
            const badgeCount =
              id === "inbox" ? openCardCount : id === "fleet" ? activeSessionCount : 0;

            return (
              <button
                key={id}
                type="button"
                aria-current={active ? "page" : undefined}
                aria-pressed={active}
                title={collapsed ? label : undefined}
                onClick={() => navigate(targetRoute)}
                className={`group relative flex min-h-[48px] flex-col items-center justify-center gap-0.5 px-1 py-1.5 text-xs font-medium transition-colors cursor-pointer md:min-h-[38px] md:flex-row md:gap-2.5 md:rounded-lg md:px-2.5 md:py-2 md:text-[13px] ${
                  collapsed ? "md:justify-center md:px-0" : "md:justify-start"
                } ${
                  active
                    ? "text-accent md:bg-accent-soft md:text-ink md:border md:border-accent-border"
                    : "text-ink-secondary hover:text-ink md:border md:border-transparent md:hover:bg-elevated"
                }`}
              >
                <span className="relative inline-flex shrink-0 items-center justify-center">
                  <Icon
                    className={`size-4 ${active ? "text-accent" : "text-ink-secondary group-hover:text-ink"}`}
                    strokeWidth={1.75}
                    aria-hidden="true"
                  />
                  {id === "inbox" && hasTier2Open && (
                    <StatusDot
                      tone="warning"
                      pulse
                      className="absolute -top-1 -left-1.5 md:left-auto md:-right-1.5"
                      data-testid="inbox-tier2-dot"
                    />
                  )}
                </span>

                <span
                  className={`truncate max-w-full leading-tight ${
                    collapsed ? "md:sr-only" : "md:flex-1 md:text-left"
                  }`}
                >
                  {label}
                </span>

                {badgeCount > 0 && (
                  <span
                    data-testid={`nav-badge-${id}`}
                    className={`font-mono-tabular inline-flex items-center justify-center rounded-full px-1.5 py-0.5 text-2xs font-semibold leading-none ${
                      id === "inbox"
                        ? "bg-accent text-accent-fg"
                        : "bg-elevated text-ink-secondary border border-border-subtle"
                    } ${
                      collapsed
                        ? "absolute top-1 right-1 md:top-1.5 md:right-1.5"
                        : "absolute top-1 right-2 md:static"
                    }`}
                  >
                    {badgeCount}
                  </span>
                )}
              </button>
            );
          })}

          {/* Mobile-only 4th tab: opens Project -> Brief drawer */}
          <button
            type="button"
            data-testid="mobile-briefs-trigger"
            aria-expanded={drawerOpen}
            aria-controls="mobile-briefs-drawer"
            onClick={() => setDrawerOpen(true)}
            className={`group relative flex min-h-[48px] flex-col items-center justify-center gap-0.5 px-1 py-1.5 text-xs font-medium transition-colors cursor-pointer md:hidden ${
              activeBriefId !== null || route.kind === "new-brief"
                ? "text-accent"
                : "text-ink-secondary hover:text-ink"
            }`}
          >
            <FolderTree className="size-4" strokeWidth={1.75} aria-hidden="true" />
            <span className="truncate max-w-full leading-tight">{t("shell.nav.mobileBriefs")}</span>
          </button>
        </nav>

        {/* Desktop Project -> Brief tree */}
        {!collapsed && (
          <div className="hidden md:block border-t border-border-subtle pt-3">
            <ProjectBriefTree
              projects={projects}
              briefs={briefs}
              openCardsByBriefId={openCardsByBriefId}
              {...(implementFlowLedgersByBriefId === undefined ? {} : { implementFlowLedgersByBriefId })}
              activeProjectId={activeProjectId}
              activeBriefId={activeBriefId}
              {...(onArchiveBrief === undefined ? {} : { onRequestArchive: setArchiveTarget })}
            />
          </div>
        )}
      </div>

      {/* Mobile native <dialog> drawer for Project -> Brief tree */}
      <dialog
        id="mobile-briefs-drawer"
        ref={drawerRef}
        aria-label={t("shell.nav.briefsTreeLabel")}
        data-testid="mobile-briefs-drawer"
        className="m-0 h-dvh max-h-none w-[min(20rem,85vw)] max-w-none border-r border-border-subtle bg-panel p-4 text-ink backdrop:bg-black/50"
        {...({ closedby: "any" } as Record<string, string>)}
        onPointerDown={(event) => {
          const dialog = drawerRef.current;
          if (dialog === null || "closedBy" in HTMLDialogElement.prototype) return;
          pressedOutsideRef.current = isOutsideDialog(event.clientX, event.clientY, dialog);
        }}
        onPointerUp={(event) => {
          const dialog = drawerRef.current;
          if (dialog === null || "closedBy" in HTMLDialogElement.prototype) return;
          if (pressedOutsideRef.current && isOutsideDialog(event.clientX, event.clientY, dialog)) {
            setDrawerOpen(false);
          }
          pressedOutsideRef.current = false;
        }}
      >
        <div className="flex items-center justify-between border-b border-border-subtle pb-3 mb-3">
          <span className="text-sm font-semibold text-ink">{t("shell.nav.briefsTreeLabel")}</span>
          <button
            type="button"
            autoFocus
            onClick={() => setDrawerOpen(false)}
            aria-label={t("shell.nav.closeDrawer")}
            className="inline-flex size-8 items-center justify-center rounded-lg border border-border-subtle bg-elevated text-ink-secondary hover:text-ink cursor-pointer"
          >
            <X className="size-4" strokeWidth={1.75} aria-hidden="true" />
          </button>
        </div>
        {drawerOpen && (
          <ProjectBriefTree
            projects={projects}
            briefs={briefs}
            openCardsByBriefId={openCardsByBriefId}
            {...(implementFlowLedgersByBriefId === undefined ? {} : { implementFlowLedgersByBriefId })}
            activeProjectId={activeProjectId}
            activeBriefId={activeBriefId}
            onAfterSelect={() => setDrawerOpen(false)}
            {...(onArchiveBrief === undefined ? {} : { onRequestArchive: setArchiveTarget })}
          />
        )}
      </dialog>

      {/* Desktop footer: Theme, Language, Signed-in Identity, Log out */}
      <div className="hidden md:flex shrink-0 flex-col gap-2.5 border-t border-border-subtle p-3">
        {collapsed ? (
          <div className="flex flex-col items-center gap-2">
            <ThemeToggle compact />
            <LocaleToggle compact />
          </div>
        ) : (
          <div className="space-y-2">
            <ThemeToggle />
            <LocaleToggle />
          </div>
        )}

        <div
          className={`flex gap-2 pt-1 ${
            collapsed ? "flex-col items-center justify-center" : "flex-col"
          }`}
        >
          <p className={collapsed ? "sr-only" : "min-w-0 truncate text-xs text-ink-secondary m-0"}>
            {t("shell.signedInAs")} <strong className="text-ink font-semibold">{username}</strong>
          </p>
          <button
            type="button"
            onClick={onLogout}
            title={t("shell.logout")}
            aria-label={t("shell.logout")}
            className={`inline-flex h-8 shrink-0 items-center justify-center gap-1.5 rounded-lg border border-border-subtle bg-elevated text-xs font-medium text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer ${
              collapsed ? "w-8 p-0" : "w-full px-2.5"
            }`}
          >
            <LogOut className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span className={collapsed ? "sr-only" : ""}>{t("shell.logout")}</span>
          </button>
        </div>
      </div>
      <ArchiveBriefDialog
        open={archiveTarget !== null}
        title={t("workspace.archiveBriefTitle")}
        description={t("workspace.archiveBriefPrompt", {
          title: archiveTarget?.requirement.title ?? "",
        })}
        confirmLabel={t("workspace.archiveBriefConfirm")}
        archivingLabel={t("workspace.archivingBrief")}
        archiving={archiving}
        onConfirm={() => void confirmArchive()}
        onCancel={() => {
          if (!archiving) setArchiveTarget(null);
        }}
      />
    </aside>
  );
}
