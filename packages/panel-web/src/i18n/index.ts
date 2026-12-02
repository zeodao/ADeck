/**
 * Type-safe i18next initialization & locale switching for `panel-web`.
 *
 * Resolution priority on initial load:
 * 1. `localStorage.getItem("panel-locale")` (`"en"` | `"zh-CN"`)
 * 2. `navigator.language` (`zh*` -> `"zh-CN"`, everything else -> `"en"`)
 *
 * Default Vitest (jsdom) and Playwright environments run with `en-US`, keeping all existing
 * English test assertions green while Chinese browsers start in `zh-CN` automatically.
 */
import i18n from "i18next";
import { useCallback, useEffect, useState } from "react";
import { initReactI18next } from "react-i18next";

import { en } from "./locales/en";
import { zhCN } from "./locales/zh-CN";
import { LOCALE_STORAGE_KEY, type Locale } from "./types";

export type { Locale, TranslationSchema } from "./types";
export { LOCALE_STORAGE_KEY } from "./types";

/** Parse a stored or browser language tag into a supported console locale. */
export function parseLocale(raw: string | null | undefined): Locale | null {
  if (raw === "en" || raw === "zh-CN") return raw;
  if (typeof raw === "string" && /^zh(?:[-_]|$)/i.test(raw.trim())) return "zh-CN";
  if (typeof raw === "string" && /^en(?:[-_]|$)/i.test(raw.trim())) return "en";
  return null;
}

/** Resolve initial locale from `localStorage` first, then `navigator.language`, else `"en"`. */
export function detectInitialLocale(): Locale {
  try {
    const stored = globalThis.localStorage?.getItem(LOCALE_STORAGE_KEY);
    if (stored === "en" || stored === "zh-CN") return stored;
  } catch {
    // Ignore storage read errors.
  }
  const navLang = typeof navigator !== "undefined" ? navigator.language : undefined;
  return parseLocale(navLang) ?? "en";
}

/** Reflect the active locale onto `<html lang="...">`. */
export function applyDocumentLang(locale: Locale): void {
  if (typeof document !== "undefined" && document.documentElement !== null) {
    document.documentElement.lang = locale;
  }
}

const initialLocale = detectInitialLocale();

if (!i18n.isInitialized) {
  void i18n.use(initReactI18next).init({
    resources: {
      en: { translation: en },
      "zh-CN": { translation: zhCN },
    },
    lng: initialLocale,
    fallbackLng: "en",
    interpolation: {
      escapeValue: false,
    },
    react: {
      useSuspense: false,
    },
  });
}

applyDocumentLang(initialLocale);

/** Switch locale, persist in `localStorage`, and update `<html lang>`. */
export function setLocale(next: Locale): void {
  try {
    globalThis.localStorage?.setItem(LOCALE_STORAGE_KEY, next);
  } catch {
    // Continue switching in-memory even if storage is blocked.
  }
  void i18n.changeLanguage(next);
  applyDocumentLang(next);
}

/** Initialize i18n language & `<html lang>` on app startup (idempotent). */
export function initI18n(): Locale {
  const locale = detectInitialLocale();
  if (i18n.language !== locale) {
    void i18n.changeLanguage(locale);
  }
  applyDocumentLang(locale);
  return locale;
}

/** React hook for reading and switching the active console locale, synced across tabs. */
export function useLocale(): {
  locale: Locale;
  setLocale: (next: Locale) => void;
} {
  const [locale, setLocalState] = useState<Locale>(() =>
    i18n.language === "zh-CN" ? "zh-CN" : "en",
  );

  useEffect(() => {
    const onLanguageChanged = (lng: string): void => {
      const normalized: Locale = lng === "zh-CN" ? "zh-CN" : "en";
      setLocalState(normalized);
      applyDocumentLang(normalized);
    };
    i18n.on("languageChanged", onLanguageChanged);

    const onStorage = (event: StorageEvent): void => {
      if (event.key !== null && event.key !== LOCALE_STORAGE_KEY) return;
      const next = event.newValue === "zh-CN" ? "zh-CN" : event.newValue === "en" ? "en" : detectInitialLocale();
      void i18n.changeLanguage(next);
      applyDocumentLang(next);
    };
    globalThis.addEventListener?.("storage", onStorage);

    return () => {
      i18n.off("languageChanged", onLanguageChanged);
      globalThis.removeEventListener?.("storage", onStorage);
    };
  }, []);

  const updateLocale = useCallback((next: Locale) => {
    setLocale(next);
  }, []);

  return { locale, setLocale: updateLocale };
}

export { i18n };
