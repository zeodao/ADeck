import { Monitor, Moon, Sun } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { useTheme, type ThemePreference } from "../../lib/theme";

const OPTIONS: readonly { value: ThemePreference; icon: typeof Moon }[] = [
  { value: "dark", icon: Moon },
  { value: "light", icon: Sun },
  { value: "system", icon: Monitor },
];

export interface ThemeToggleProps {
  compact?: boolean;
}

/** Segmented Dark / Light / System selector synced with `localStorage` and `<meta name="color-scheme">`. */
export function ThemeToggle({ compact = false }: ThemeToggleProps): ReactElement {
  const { t } = useTranslation();
  const { preference, setTheme } = useTheme();

  if (compact) {
    const next: ThemePreference =
      preference === "dark" ? "light" : preference === "light" ? "system" : "dark";
    const ActiveIcon = OPTIONS.find((opt) => opt.value === preference)?.icon ?? Moon;
    return (
      <button
        type="button"
        onClick={() => setTheme(next)}
        aria-label={t("theme.switchTo", { theme: t(`theme.${preference}`) })}
        title={t("theme.switchTo", { theme: t(`theme.${preference}`) })}
        className="inline-flex size-8 p-0 items-center justify-center rounded-[8px] border border-border-subtle bg-elevated text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
      >
        <ActiveIcon className="size-4" strokeWidth={1.75} aria-hidden="true" />
      </button>
    );
  }

  return (
    <div
      role="group"
      aria-label={t("theme.label")}
      className="grid grid-cols-3 gap-1 rounded-[8px] border border-border-subtle bg-canvas p-0.5"
    >
      {OPTIONS.map(({ value, icon: Icon }) => {
        const active = preference === value;
        const label = t(`theme.${value}`);
        return (
          <button
            key={value}
            type="button"
            aria-pressed={active}
            onClick={() => setTheme(value)}
            title={label}
            className={`inline-flex items-center justify-center gap-1 rounded-[6px] px-2 py-1 text-xs font-medium transition-colors cursor-pointer ${
              active
                ? "bg-elevated text-ink shadow-xs border border-border-strong"
                : "text-ink-muted hover:text-ink border border-transparent"
            }`}
          >
            <Icon className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
            <span>{label}</span>
          </button>
        );
      })}
    </div>
  );
}
