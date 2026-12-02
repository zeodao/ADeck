import { Command, Plus, Radar } from "lucide-react";
import type { ReactElement, ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type { ConnectionState } from "../../api/sse_store";
import { StatusDot, type StatusDotTone } from "../ui";
import { LocaleToggle } from "./LocaleToggle";
import { ThemeToggle } from "./ThemeToggle";

export interface TopbarProps {
  connection: ConnectionState | null;
  requirementPicker: ReactNode;
  commandSlot?: ReactNode;
}

const CONNECTION_TONE: Record<ConnectionState, StatusDotTone> = {
  live: "success",
  connecting: "info",
  reconnecting: "warning",
  idle: "neutral",
};

/**
 * Sticky 56px workbench context bar hosting mobile chrome controls, `RequirementPicker`,
 * Phase 2 `Cmd+K` slot, and the single SSE live status capsule (visible at all breakpoints).
 */
export function Topbar({
  connection,
  requirementPicker,
  commandSlot,
}: TopbarProps): ReactElement {
  const { t } = useTranslation();

  return (
    <header
      data-testid="workbench-topbar"
      className="sticky top-0 z-30 flex min-h-[56px] flex-wrap items-center justify-between gap-x-3 gap-y-2 border-b border-border-subtle bg-panel/90 px-3 py-2 backdrop-blur-md md:flex-nowrap md:px-5"
    >
      {/* Mobile-only brand mark (desktop shows brand in Sidebar) */}
      <div className="flex items-center gap-2 md:hidden">
        <span className="flex size-7 items-center justify-center rounded-[8px] bg-accent-soft text-accent border border-accent-border">
          <Radar className="size-4" strokeWidth={1.75} aria-hidden="true" />
        </span>
        <span className="text-sm font-semibold text-ink">{t("shell.brand")}</span>
      </div>

      {/* Right slot: mobile quick theme/locale + Phase 2 Cmd+K + SSE Connection capsule */}
      <div className="flex shrink-0 items-center gap-1.5 md:order-3 md:gap-2.5">
        <div className="flex items-center gap-1.5 md:hidden">
          <ThemeToggle compact />
          <LocaleToggle compact />
        </div>

        <div data-testid="topbar-command-slot" className="hidden md:block">
          {commandSlot ?? (
            <span
              className="inline-flex items-center gap-1.5 rounded-[8px] border border-border-subtle bg-elevated/70 px-2.5 py-1 text-xs text-ink-muted select-none"
              title={t("shell.openCommandPalette")}
            >
              <Command className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("shell.commandShortcutHint")}</span>
              <kbd className="rounded border border-border-subtle bg-panel px-1 py-0.5 font-mono-tabular text-[10px] text-ink-secondary">
                ⌘K
              </kbd>
            </span>
          )}
        </div>

        {connection !== null && (
          <div className="inline-flex items-center gap-1.5 rounded-full border border-border-subtle bg-elevated px-2.5 py-1 text-xs font-medium text-ink-secondary md:px-3">
            <StatusDot
              tone={CONNECTION_TONE[connection]}
              pulse={connection === "live" || connection === "reconnecting"}
            />
            <span className="sr-only">{t("shell.liveUpdates")} </span>
            <span data-testid="connection" className="font-mono-tabular text-ink">
              {connection}
            </span>
          </div>
        )}
      </div>

      {/* RequirementPicker context controls */}
      <div className="order-3 flex w-full min-w-0 items-center gap-2 md:order-2 md:w-auto md:flex-1">
        {requirementPicker}
      </div>
    </header>
  );
}

export interface RequirementPickerProps {
  projects: readonly { project_id: string; name: string }[];
  briefs: readonly { brief_id: string; title: string }[];
  projectId: string | null;
  briefId: string | null;
  creatingNewBrief: boolean;
  newBriefValue: string;
  onProjectChange: (projectId: string) => void;
  onBriefChange: (briefId: string) => void;
}

/**
 * The requirement every scoped view renders: one project, one of its briefs.
 * Preserves `data-testid="requirement-picker"`, `#requirement-project`, `#requirement-brief`, and
 * `+ New Brief` option while keeping 390px mobile zero-overflow.
 */
export function RequirementPicker({
  projects,
  briefs,
  projectId,
  briefId,
  creatingNewBrief,
  newBriefValue,
  onProjectChange,
  onBriefChange,
}: RequirementPickerProps): ReactElement | null {
  const { t } = useTranslation();
  if (projectId === null) return null;

  return (
    <div
      className="flex flex-wrap items-center gap-2 min-w-0 max-w-full"
      data-testid="requirement-picker"
    >
      <div className="flex items-center gap-1.5 min-w-0">
        <label
          htmlFor="requirement-project"
          className="text-xs font-medium text-ink-muted shrink-0"
        >
          {t("shell.picker.projectLabel")}
        </label>
        <select
          id="requirement-project"
          value={projectId}
          onChange={(event) => onProjectChange(event.target.value)}
          className="h-8 max-w-[140px] sm:max-w-[200px] truncate rounded-[8px] border border-border-subtle bg-elevated px-2.5 text-xs font-medium text-ink focus-visible:border-accent"
        >
          {projects.map((project) => (
            <option key={project.project_id} value={project.project_id}>
              {project.name}
            </option>
          ))}
        </select>
      </div>

      <span className="text-border-strong hidden sm:inline" aria-hidden="true">
        /
      </span>

      <div className="flex items-center gap-1.5 min-w-0">
        <label
          htmlFor="requirement-brief"
          className="text-xs font-medium text-ink-muted shrink-0"
        >
          {t("shell.picker.requirementLabel")}
        </label>
        <select
          id="requirement-brief"
          value={creatingNewBrief ? newBriefValue : (briefId ?? "")}
          disabled={briefs.length === 0}
          onChange={(event) => onBriefChange(event.target.value)}
          className="h-8 max-w-[155px] sm:max-w-[240px] truncate rounded-[8px] border border-border-subtle bg-elevated px-2.5 text-xs font-medium text-ink disabled:opacity-60 focus-visible:border-accent"
        >
          {briefs.length === 0 ? (
            <option value="">{t("shell.picker.noBriefYet")}</option>
          ) : (
            <>
              {briefs.map((brief) => (
                <option key={brief.brief_id} value={brief.brief_id}>
                  {brief.title}
                </option>
              ))}
              <option value={newBriefValue}>{t("shell.picker.newBriefOption")}</option>
            </>
          )}
        </select>
      </div>

      {briefs.length > 0 && !creatingNewBrief && (
        <button
          type="button"
          onClick={() => onBriefChange(newBriefValue)}
          title={t("shell.picker.newBriefOption")}
          className="hidden lg:inline-flex h-8 shrink-0 items-center gap-1 rounded-[8px] border border-border-subtle bg-elevated px-2.5 text-xs font-medium text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
        >
          <Plus className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("shell.picker.newBriefOption").replace(/^\+\s*/, "")}</span>
        </button>
      )}
    </div>
  );
}
