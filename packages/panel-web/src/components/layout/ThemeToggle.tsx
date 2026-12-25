import { Monitor, Moon, Palette, Sun } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { useTheme, type ThemePreference, type ThemePreset } from "../../lib/theme";

const OPTIONS: readonly { value: ThemePreference; icon: typeof Moon }[] = [
  { value: "dark", icon: Moon },
  { value: "light", icon: Sun },
  { value: "system", icon: Monitor },
];

const PRESETS: readonly { value: ThemePreset; swatch: string }[] = [
  { value: "default", swatch: "linear-gradient(135deg,#0b0d12 50%,#38bdf8 50%)" },
  { value: "obsidian", swatch: "linear-gradient(135deg,#05070d 45%,#a78bfa 100%)" },
  { value: "porcelain", swatch: "linear-gradient(135deg,#eef2f8 45%,#38bdf8 100%)" },
  { value: "carbon", swatch: "linear-gradient(135deg,#090807 45%,#fbbf24 100%)" },
];

export interface ThemeToggleProps {
  compact?: boolean;
  showPresets?: boolean;
}

/** Segmented Dark / Light / System selector + additive tactile presets synced with `localStorage`. */
export function ThemeToggle({ compact = false, showPresets = true }: ThemeToggleProps): ReactElement {
  const { t } = useTranslation();
  const { preference, setTheme, preset, setPreset } = useTheme();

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
        className="inline-flex size-8 p-0 items-center justify-center rounded-sm border border-border-subtle bg-elevated text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
      >
        <ActiveIcon className="size-4" strokeWidth={1.75} aria-hidden="true" />
      </button>
    );
  }

  return (
    <div className="space-y-2">
      <div
        role="group"
        aria-label={t("theme.label")}
        className="grid grid-cols-3 gap-1 rounded-sm border border-border-subtle bg-canvas p-0.5"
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
              className={`inline-flex items-center justify-center gap-1 rounded-xs px-2 py-1 text-xs font-medium transition-colors cursor-pointer ${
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

      {showPresets && (
        <div
          role="group"
          aria-label={t("theme.presets.label")}
          className="grid grid-cols-2 gap-1"
        >
          {PRESETS.map(({ value, swatch }) => {
            const active = preset === value;
            const label = t(`theme.presets.${value}`);
            return (
              <button
                key={value}
                type="button"
                aria-pressed={active}
                data-testid={`theme-preset-${value}`}
                onClick={() => setPreset(value)}
                className={`inline-flex items-center gap-1.5 rounded-xs px-2 py-1 text-xs font-medium transition-colors cursor-pointer border ${
                  active
                    ? "bg-elevated text-ink border-border-strong shadow-xs"
                    : "bg-canvas/50 text-ink-secondary border-border-subtle hover:border-border-strong hover:text-ink"
                }`}
              >
                <span
                  aria-hidden="true"
                  className="size-3 shrink-0 rounded-full border border-border-strong"
                  style={{ background: swatch }}
                />
                <span className="truncate">{label}</span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}

/** Compact preset switcher button cycling through default / obsidian / porcelain / carbon. */
export function ThemePresetCycleButton(): ReactElement {
  const { t } = useTranslation();
  const { preset, setPreset } = useTheme();
  const order: readonly ThemePreset[] = ["obsidian", "porcelain", "carbon", "default"];
  const currentIdx = order.indexOf(preset);
  const next = order[(currentIdx + 1) % order.length] ?? "obsidian";

  return (
    <button
      type="button"
      data-testid="theme-preset-cycle"
      onClick={() => setPreset(next)}
      title={t("theme.presets.switchTo", { preset: t(`theme.presets.${next}`) })}
      aria-label={t("theme.presets.switchTo", { preset: t(`theme.presets.${next}`) })}
      className="inline-flex h-8 items-center gap-1.5 rounded-full border border-border-subtle bg-elevated px-2.5 text-xs font-medium text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
    >
      <Palette className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
      <span className="hidden sm:inline">{t(`theme.presets.${preset}`)}</span>
    </button>
  );
}
