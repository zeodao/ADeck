import {
  Activity,
  FileCode2,
  GitBranch,
  Inbox,
  KeyRound,
  LogOut,
  PanelLeftClose,
  PanelLeftOpen,
  Radar,
} from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { StatusDot } from "../ui";
import { LocaleToggle } from "./LocaleToggle";
import { ThemeToggle } from "./ThemeToggle";

export type ShellPaneId = "inbox" | "spec-studio" | "pipeline-dag" | "fleet" | "tokens";

export interface SidebarProps {
  pane: ShellPaneId;
  onSelectPane: (pane: ShellPaneId) => void;
  openCardCount: number;
  hasTier2Open: boolean;
  activeSessionCount: number;
  collapsed: boolean;
  onToggleCollapse: () => void;
  username: string;
  onLogout: () => void;
}

const NAV_ITEMS: readonly {
  id: ShellPaneId;
  labelKey:
    | "shell.views.inbox"
    | "shell.views.specStudio"
    | "shell.views.pipelineDag"
    | "shell.views.fleet"
    | "shell.views.tokens";
  icon: typeof Inbox;
}[] = [
  { id: "inbox", labelKey: "shell.views.inbox", icon: Inbox },
  { id: "spec-studio", labelKey: "shell.views.specStudio", icon: FileCode2 },
  { id: "pipeline-dag", labelKey: "shell.views.pipelineDag", icon: GitBranch },
  { id: "fleet", labelKey: "shell.views.fleet", icon: Activity },
  { id: "tokens", labelKey: "shell.views.tokens", icon: KeyRound },
];

/**
 * Precision Mission Control navigation rail:
 * - Desktop (`>= 768px`): collapsible left sidebar (`228px` expanded / `64px` icon rail) with
 *   footer theme, locale, identity, and log-out controls.
 * - Mobile (`< 768px`): single semantic `<nav>` lifts seamlessly into a fixed bottom 5-tab bar
 *   (`>= 48px` touch target + `env(safe-area-inset-bottom)`), avoiding duplicate nav buttons.
 */
export function Sidebar({
  pane,
  onSelectPane,
  openCardCount,
  hasTier2Open,
  activeSessionCount,
  collapsed,
  onToggleCollapse,
  username,
  onLogout,
}: SidebarProps): ReactElement {
  const { t } = useTranslation();

  return (
    <aside
      data-testid="workbench-sidebar"
      data-collapsed={collapsed ? "true" : "false"}
      className={`contents md:sticky md:top-0 md:flex md:h-dvh md:shrink-0 md:flex-col md:border-r md:border-border-subtle md:bg-panel motion-safe:md:transition-[width] motion-safe:md:duration-200 ${
        collapsed ? "md:w-[64px]" : "md:w-[228px]"
      }`}
    >
      {/* Desktop brand header & collapse trigger */}
      <div
        className={`hidden md:flex h-14 items-center border-b border-border-subtle px-3 ${
          collapsed ? "justify-center" : "justify-between"
        }`}
      >
        {!collapsed && (
          <div className="flex items-center gap-2 min-w-0">
            <span className="flex size-7 shrink-0 items-center justify-center rounded-[8px] bg-accent-soft text-accent border border-accent-border">
              <Radar className="size-4" strokeWidth={1.75} aria-hidden="true" />
            </span>
            <div className="min-w-0">
              <div className="text-sm font-semibold tracking-tight text-ink leading-none">
                {t("shell.brand")}
              </div>
              <div className="mt-0.5 truncate text-[11px] text-ink-muted leading-none">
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
          className="inline-flex size-8 p-0 shrink-0 items-center justify-center rounded-[8px] border border-transparent text-ink-secondary hover:bg-elevated hover:border-border-subtle hover:text-ink cursor-pointer"
        >
          {collapsed ? (
            <PanelLeftOpen className="size-4" strokeWidth={1.75} aria-hidden="true" />
          ) : (
            <PanelLeftClose className="size-4" strokeWidth={1.75} aria-hidden="true" />
          )}
        </button>
      </div>

      {/* Single semantic nav: fixed bottom tabs on mobile, vertical rail on desktop */}
      <nav
        aria-label={t("shell.viewsNavLabel")}
        className="fixed inset-x-0 bottom-0 z-40 grid grid-cols-5 border-t border-border-subtle bg-panel/95 backdrop-blur-md pb-[env(safe-area-inset-bottom)] md:static md:inset-auto md:z-auto md:flex md:flex-1 md:flex-col md:gap-1 md:overflow-y-auto md:border-t-0 md:bg-transparent md:backdrop-blur-none md:p-2 md:pb-2"
      >
        {NAV_ITEMS.map(({ id, labelKey, icon: Icon }) => {
          const active = pane === id;
          const label = t(labelKey);
          const badgeCount =
            id === "inbox" ? openCardCount : id === "fleet" ? activeSessionCount : 0;

          return (
            <button
              key={id}
              type="button"
              aria-pressed={active}
              title={collapsed ? label : undefined}
              onClick={() => onSelectPane(id)}
              className={`group relative flex min-h-[48px] flex-col items-center justify-center gap-0.5 px-1 py-1.5 text-[10px] font-medium transition-colors cursor-pointer md:min-h-[38px] md:flex-row md:gap-2.5 md:rounded-[8px] md:px-2.5 md:py-2 md:text-[13px] ${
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
                  className={`font-mono-tabular inline-flex items-center justify-center rounded-full px-1.5 py-0.5 text-[10px] font-semibold leading-none ${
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
      </nav>

      {/* Desktop footer: Theme, Language, Signed-in Identity, Log out */}
      <div className="hidden md:flex flex-col gap-2.5 border-t border-border-subtle p-3">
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
            className={`inline-flex h-8 shrink-0 items-center justify-center gap-1.5 rounded-[8px] border border-border-subtle bg-elevated text-xs font-medium text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer ${
              collapsed ? "w-8 p-0" : "w-full px-2.5"
            }`}
          >
            <LogOut className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span className={collapsed ? "sr-only" : ""}>{t("shell.logout")}</span>
          </button>
        </div>
      </div>
    </aside>
  );
}
