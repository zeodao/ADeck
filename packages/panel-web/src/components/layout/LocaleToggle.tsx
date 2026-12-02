import { Languages } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { useLocale, type Locale } from "../../i18n";

export interface LocaleToggleProps {
  compact?: boolean;
}

/** One-click `EN / 中文` switcher updating `i18next`, `localStorage`, and `<html lang>`. */
export function LocaleToggle({ compact = false }: LocaleToggleProps): ReactElement {
  const { t } = useTranslation();
  const { locale, setLocale } = useLocale();

  if (compact) {
    const next: Locale = locale === "en" ? "zh-CN" : "en";
    return (
      <button
        type="button"
        onClick={() => setLocale(next)}
        aria-label={t("locale.switchLabel")}
        title={t("locale.switchLabel")}
        className="inline-flex h-8 items-center gap-1 rounded-[8px] border border-border-subtle bg-elevated px-2 text-xs font-semibold text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
      >
        <Languages className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
        <span>{locale === "en" ? t("locale.en") : t("locale.zhCN")}</span>
      </button>
    );
  }

  return (
    <div
      role="group"
      aria-label={t("locale.label")}
      className="grid grid-cols-2 gap-1 rounded-[8px] border border-border-subtle bg-canvas p-0.5"
    >
      <button
        type="button"
        aria-pressed={locale === "en"}
        onClick={() => setLocale("en")}
        className={`rounded-[6px] px-2 py-1 text-xs font-medium transition-colors cursor-pointer ${
          locale === "en"
            ? "bg-elevated text-ink shadow-xs border border-border-strong"
            : "text-ink-muted hover:text-ink border border-transparent"
        }`}
      >
        {t("locale.en")}
      </button>
      <button
        type="button"
        aria-pressed={locale === "zh-CN"}
        onClick={() => setLocale("zh-CN")}
        className={`rounded-[6px] px-2 py-1 text-xs font-medium transition-colors cursor-pointer ${
          locale === "zh-CN"
            ? "bg-elevated text-ink shadow-xs border border-border-strong"
            : "text-ink-muted hover:text-ink border border-transparent"
        }`}
      >
        {t("locale.zhCN")}
      </button>
    </div>
  );
}
