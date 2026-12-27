/**
 * Global `Cmd+K` / `Ctrl+K` Command Palette (`cmdk` hosted inside native `<dialog>.showModal()`).
 *
 * Follows `modern-web-guidance` `dialog` & `light-dismiss-a-dialog`:
 * - Uses native `<dialog>.showModal()` without manual focus trapping or `body { overflow: hidden }`.
 * - Resets `dialog.returnValue = ""` on close.
 * - Includes pointerdown/pointerup outside-bounds light-dismiss fallback when `closedBy` is missing.
 * - Degrades gracefully in `jsdom` where `HTMLDialogElement.prototype.showModal` is unimplemented.
 */
import { Command } from "cmdk";
import { Activity, FolderGit2, Inbox, KeyRound, Languages, Monitor, Moon, PanelLeft, Plus, Search, Sun, FileCode2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { BriefSummary, ProjectResponse } from "../../api/hub_rest";
import { setLocale } from "../../i18n";
import { setThemePreference, setThemePreset } from "../../lib/theme";
import type { ShellPaneId } from "../layout";

export interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  onSelectPane: (pane: ShellPaneId) => void;
  projects: readonly ProjectResponse[];
  onSelectProject: (projectId: string) => void;
  briefs: readonly BriefSummary[];
  onSelectBrief: (brief: BriefSummary) => void;
  hasActiveProject: boolean;
  onNewBrief: () => void;
  onToggleSidebar: () => void;
}

const ITEM_CLASS =
  "flex items-center gap-2.5 rounded-lg px-3 py-2 text-sm text-ink-secondary cursor-pointer select-none transition-colors aria-selected:bg-accent-soft aria-selected:text-ink data-[selected=true]:bg-accent-soft data-[selected=true]:text-ink";

const GROUP_HEADING_CLASS =
  "[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1.5 [&_[cmdk-group-heading]]:text-2xs [&_[cmdk-group-heading]]:font-semibold [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wider [&_[cmdk-group-heading]]:text-ink-muted";

export function CommandPalette({
  open,
  onClose,
  onSelectPane,
  projects,
  onSelectProject,
  briefs,
  onSelectBrief,
  hasActiveProject,
  onNewBrief,
  onToggleSidebar,
}: CommandPaletteProps): ReactElement {
  const { t } = useTranslation();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const pressedOutsideRef = useRef(false);
  const [search, setSearch] = useState("");

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog === null) return;

    if (open) {
      setSearch("");
      if (!dialog.open) {
        if (typeof dialog.showModal === "function") {
          dialog.showModal();
        } else {
          dialog.setAttribute("open", "");
        }
      }
      inputRef.current?.focus();
    } else if (dialog.open) {
      if (typeof dialog.close === "function") {
        dialog.close();
      } else {
        dialog.removeAttribute("open");
      }
      dialog.returnValue = "";
    }
  }, [open]);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog === null) return;

    const handleClose = (): void => {
      dialog.returnValue = "";
      // Ignore stale queued `close` tasks if the dialog has already been reopened via showModal().
      if (!dialog.open && open) onClose();
    };
    const handleCancel = (): void => {
      onClose();
    };

    dialog.addEventListener("close", handleClose);
    dialog.addEventListener("cancel", handleCancel);
    return () => {
      dialog.removeEventListener("close", handleClose);
      dialog.removeEventListener("cancel", handleCancel);
    };
  }, [open, onClose]);

  const isOutsideDialog = (clientX: number, clientY: number, dialog: HTMLDialogElement): boolean => {
    const rect = dialog.getBoundingClientRect();
    return (
      clientX < rect.left ||
      clientX > rect.right ||
      clientY < rect.top ||
      clientY > rect.bottom
    );
  };

  function runAndClose(action: () => void): void {
    action();
    onClose();
  }

  return (
    <dialog
      ref={dialogRef}
      aria-label={t("command.dialogAria")}
      data-testid="command-palette-dialog"
      className="max-w-[min(36rem,calc(100vw-2rem))]"
      {...({ closedby: "any" } as Record<string, string>)}
      onPointerDown={(event) => {
        const dialog = dialogRef.current;
        if (dialog === null || "closedBy" in HTMLDialogElement.prototype) return;
        pressedOutsideRef.current = isOutsideDialog(event.clientX, event.clientY, dialog);
      }}
      onPointerUp={(event) => {
        const dialog = dialogRef.current;
        if (dialog === null || "closedBy" in HTMLDialogElement.prototype) return;
        if (pressedOutsideRef.current && isOutsideDialog(event.clientX, event.clientY, dialog)) {
          onClose();
        }
        pressedOutsideRef.current = false;
      }}
    >
      {open && (
        <Command label={t("command.dialogAria")} className="flex flex-col bg-panel text-ink">
        <div className="flex items-center gap-2.5 border-b border-border-subtle px-4 py-3">
          <Search className="size-4 shrink-0 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
          <Command.Input
            ref={inputRef}
            value={search}
            onValueChange={setSearch}
            placeholder={t("command.placeholder")}
            data-testid="command-palette-input"
            className="w-full border-none bg-transparent p-0 text-sm text-ink placeholder:text-ink-muted focus:outline-none focus-visible:outline-none focus-visible:shadow-none"
          />
          <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5 font-mono-tabular text-2xs text-ink-muted">
            ESC
          </kbd>
        </div>

        <Command.List className="max-h-[360px] overflow-y-auto p-2 space-y-2">
          <Command.Empty className="py-8 text-center text-sm text-ink-muted">
            {t("command.empty")}
          </Command.Empty>

          <Command.Group heading={t("command.groups.views")} className={GROUP_HEADING_CLASS}>
            <Command.Item
              value={`view inbox Attention Inbox ${t("shell.views.inbox")}`}
              onSelect={() => runAndClose(() => onSelectPane("inbox"))}
              className={ITEM_CLASS}
            >
              <Inbox className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("shell.views.inbox")}</span>
            </Command.Item>
            <Command.Item
              value={`view fleet monitor Fleet Monitor ${t("shell.views.fleet")}`}
              onSelect={() => runAndClose(() => onSelectPane("fleet"))}
              className={ITEM_CLASS}
            >
              <Activity className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("shell.views.fleet")}</span>
            </Command.Item>
            <Command.Item
              value={`view worker tokens Worker Tokens ${t("shell.views.tokens")}`}
              onSelect={() => runAndClose(() => onSelectPane("tokens"))}
              className={ITEM_CLASS}
            >
              <KeyRound className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("shell.views.tokens")}</span>
            </Command.Item>
          </Command.Group>

          {projects.length > 0 && (
            <Command.Group heading={t("command.groups.projects")} className={GROUP_HEADING_CLASS}>
              {projects.map((project) => (
                <Command.Item
                  key={project.project_id}
                  value={`project ${project.name} ${project.project_id}`}
                  onSelect={() => runAndClose(() => onSelectProject(project.project_id))}
                  className={ITEM_CLASS}
                >
                  <FolderGit2
                    className="size-4 text-ink-muted"
                    strokeWidth={1.75}
                    aria-hidden="true"
                  />
                  <span className="flex-1 truncate">{project.name}</span>
                  <code className="font-mono-tabular text-2xs text-ink-muted">
                    {project.project_id}
                  </code>
                </Command.Item>
              ))}
            </Command.Group>
          )}

          {(briefs.length > 0 || hasActiveProject) && (
            <Command.Group heading={t("command.groups.briefs")} className={GROUP_HEADING_CLASS}>
              {briefs.map((brief) => (
                <Command.Item
                  key={brief.brief_id}
                  value={`brief ${brief.requirement.title} ${brief.brief_id}`}
                  onSelect={() => runAndClose(() => onSelectBrief(brief))}
                  className={ITEM_CLASS}
                >
                  <FileCode2
                    className="size-4 text-ink-muted"
                    strokeWidth={1.75}
                    aria-hidden="true"
                  />
                  <span className="flex-1 truncate">{brief.requirement.title}</span>
                  <code className="font-mono-tabular text-2xs text-ink-muted">
                    {brief.brief_id}
                  </code>
                </Command.Item>
              ))}
              {hasActiveProject && (
                <Command.Item
                  value={`new brief ${t("command.actions.newBrief")}`}
                  onSelect={() => runAndClose(onNewBrief)}
                  className={ITEM_CLASS}
                >
                  <Plus className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <span>{t("command.actions.newBrief")}</span>
                </Command.Item>
              )}
            </Command.Group>
          )}

          <Command.Group
            heading={t("command.groups.preferences")}
            className={GROUP_HEADING_CLASS}
          >
            <Command.Item
              value={`theme dark Theme: Dark ${t("command.actions.themeDark")}`}
              onSelect={() => runAndClose(() => setThemePreference("dark"))}
              className={ITEM_CLASS}
            >
              <Moon className="size-4 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("command.actions.themeDark")}</span>
            </Command.Item>
            <Command.Item
              value={`theme light Theme: Light ${t("command.actions.themeLight")}`}
              onSelect={() => runAndClose(() => setThemePreference("light"))}
              className={ITEM_CLASS}
            >
              <Sun className="size-4 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("command.actions.themeLight")}</span>
            </Command.Item>
            <Command.Item
              value={`theme system Theme: System ${t("command.actions.themeSystem")}`}
              onSelect={() => runAndClose(() => setThemePreference("system"))}
              className={ITEM_CLASS}
            >
              <Monitor className="size-4 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("command.actions.themeSystem")}</span>
            </Command.Item>
            <Command.Item
              value={`theme preset obsidian ${t("theme.presets.obsidian")}`}
              onSelect={() => runAndClose(() => setThemePreset("obsidian"))}
              className={ITEM_CLASS}
            >
              <span className="size-3.5 rounded-full border border-border-strong bg-[#05070d]" aria-hidden="true" />
              <span>{t("theme.presets.obsidian")}</span>
            </Command.Item>
            <Command.Item
              value={`theme preset porcelain ${t("theme.presets.porcelain")}`}
              onSelect={() => runAndClose(() => setThemePreset("porcelain"))}
              className={ITEM_CLASS}
            >
              <span className="size-3.5 rounded-full border border-border-strong bg-[#eef2f8]" aria-hidden="true" />
              <span>{t("theme.presets.porcelain")}</span>
            </Command.Item>
            <Command.Item
              value={`theme preset carbon ${t("theme.presets.carbon")}`}
              onSelect={() => runAndClose(() => setThemePreset("carbon"))}
              className={ITEM_CLASS}
            >
              <span className="size-3.5 rounded-full border border-border-strong bg-[#090807]" aria-hidden="true" />
              <span>{t("theme.presets.carbon")}</span>
            </Command.Item>
            <Command.Item
              value={`language english Language: English ${t("command.actions.localeEn")}`}
              onSelect={() => runAndClose(() => setLocale("en"))}
              className={ITEM_CLASS}
            >
              <Languages className="size-4 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("command.actions.localeEn")}</span>
            </Command.Item>
            <Command.Item
              value={`language chinese zh-CN Language: 中文 ${t("command.actions.localeZh")}`}
              onSelect={() => runAndClose(() => setLocale("zh-CN"))}
              className={ITEM_CLASS}
            >
              <Languages className="size-4 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("command.actions.localeZh")}</span>
            </Command.Item>
            <Command.Item
              value={`sidebar toggle Toggle Sidebar ${t("command.actions.toggleSidebar")}`}
              onSelect={() => runAndClose(onToggleSidebar)}
              className={ITEM_CLASS}
            >
              <PanelLeft className="size-4 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("command.actions.toggleSidebar")}</span>
            </Command.Item>
          </Command.Group>
        </Command.List>
      </Command>
      )}
    </dialog>
  );
}
