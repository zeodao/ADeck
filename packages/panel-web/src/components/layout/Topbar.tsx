import { Command, Radar } from "lucide-react";
import type { ReactElement, ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type { ConnectionState } from "../../api/sse_store";
import { connectionLabel } from "../../lib/enum_labels";
import { StatusDot, type StatusDotTone } from "../ui";
import { LocaleToggle } from "./LocaleToggle";
import { ThemeToggle } from "./ThemeToggle";

export interface TopbarProps {
  connection: ConnectionState | null;
  breadcrumb: ReactNode;
  commandSlot?: ReactNode;
}

const CONNECTION_TONE: Record<ConnectionState, StatusDotTone> = {
  live: "success",
  connecting: "info",
  reconnecting: "warning",
  idle: "neutral",
};

/**
 * Sticky 56px workbench context bar hosting mobile chrome controls, route breadcrumb,
 * `Cmd+K` slot, and the single SSE live status capsule (visible at all breakpoints).
 */
export function Topbar({
  connection,
  breadcrumb,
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
        <span className="flex size-7 items-center justify-center rounded-lg bg-accent-soft text-accent border border-accent-border">
          <Radar className="size-4" strokeWidth={1.75} aria-hidden="true" />
        </span>
        <span className="text-sm font-semibold text-ink">{t("shell.brand")}</span>
      </div>

      {/* Right slot: mobile quick theme/locale + Cmd+K + SSE Connection capsule */}
      <div className="flex shrink-0 items-center gap-1.5 md:order-3 md:gap-2.5">
        <div className="flex items-center gap-1.5 md:hidden">
          <ThemeToggle compact />
          <LocaleToggle compact />
        </div>

        <div data-testid="topbar-command-slot" className="hidden md:block">
          {commandSlot ?? (
            <span
              className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-elevated/70 px-2.5 py-1 text-xs text-ink-muted select-none"
              title={t("shell.openCommandPalette")}
            >
              <Command className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("shell.commandShortcutHint")}</span>
              <kbd className="rounded border border-border-subtle bg-panel px-1 py-0.5 font-mono-tabular text-2xs text-ink-secondary">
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
              {connectionLabel(connection, t)}
            </span>
          </div>
        )}
      </div>

      {/* Route breadcrumb */}
      <div className="order-3 flex w-full min-w-0 items-center gap-2 md:order-2 md:w-auto md:flex-1">
        {breadcrumb}
      </div>
    </header>
  );
}
