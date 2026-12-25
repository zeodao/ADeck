/**
 * Theme preference controller (`dark` | `light` | `system`) for Precision Mission Control.
 *
 * Follows `modern-web-guidance` `dark-mode` & `dark-mode-toggle`:
 * - Default when unset is `"dark"` (Dark-first command console).
 * - Explicit `"system"` persists `"light dark"` so a reload preserves the user's choice rather than
 *   falling back to the unset Dark-first default.
 * - Updates `<meta name="color-scheme">` so CSS `:root:has(> head > meta[name="color-scheme"])` and
 *   `light-dark()` adapt both custom surfaces and native browser UI atomically.
 * - Syncs across tabs via `window`'s `storage` event and reacts to OS `matchMedia` changes without
 *   overwriting the stored override.
 */
import { useCallback, useEffect, useState } from "react";

export type ThemePreference = "dark" | "light" | "system";
export type ResolvedTheme = "dark" | "light";
export type ThemePreset = "default" | "obsidian" | "porcelain" | "carbon";

export const THEME_STORAGE_KEY = "panel-color-scheme";
export const THEME_PRESET_STORAGE_KEY = "panel-theme-preset";

type ThemeListener = (preference: ThemePreference) => void;
type PresetListener = (preset: ThemePreset) => void;
const listeners = new Set<ThemeListener>();
const presetListeners = new Set<PresetListener>();

const PRESET_POLARITY: Record<Exclude<ThemePreset, "default">, ThemePreference> = {
  obsidian: "dark",
  porcelain: "light",
  carbon: "dark",
};

/** Map a stored preset string to a typed `ThemePreset`. */
export function parseStoredPreset(raw: string | null): ThemePreset {
  if (raw === "obsidian" || raw === "porcelain" || raw === "carbon") return raw;
  return "default";
}

/** Read the current persisted tactile preset (`"default"` when unset). */
export function getThemePreset(): ThemePreset {
  try {
    return parseStoredPreset(globalThis.localStorage?.getItem(THEME_PRESET_STORAGE_KEY) ?? null);
  } catch {
    return "default";
  }
}

/** Apply `preset` to `<html data-theme>` without removing existing color-scheme rules. */
export function applyThemePreset(preset: ThemePreset): void {
  if (typeof document === "undefined" || document.documentElement === null) return;
  if (preset === "default") {
    delete document.documentElement.dataset.theme;
  } else {
    document.documentElement.dataset.theme = preset;
  }
}

/** Persist `preset`, apply `<html data-theme>`, sync `<meta name="color-scheme">` polarity, and notify hooks. */
export function setThemePreset(preset: ThemePreset): void {
  try {
    globalThis.localStorage?.setItem(THEME_PRESET_STORAGE_KEY, preset);
  } catch {
    // Continue applying in-memory even if storage is blocked.
  }
  applyThemePreset(preset);
  if (preset !== "default") {
    setThemePreference(PRESET_POLARITY[preset]);
  }
  for (const listener of presetListeners) {
    listener(preset);
  }
}

/** Map a stored `<meta name="color-scheme">` string to a typed preference. */
export function parseStoredTheme(raw: string | null): ThemePreference {
  if (raw === "light") return "light";
  if (raw === "light dark" || raw === "system") return "system";
  return "dark";
}

/** Map a typed preference to the `<meta name="color-scheme">` content value. */
export function toMetaColorScheme(preference: ThemePreference): "dark" | "light" | "light dark" {
  switch (preference) {
    case "dark":
      return "dark";
    case "light":
      return "light";
    case "system":
      return "light dark";
  }
}

/** Read the current persisted preference (Dark-first when unset or when storage is unavailable). */
export function getThemePreference(): ThemePreference {
  try {
    return parseStoredTheme(globalThis.localStorage?.getItem(THEME_STORAGE_KEY) ?? null);
  } catch {
    return "dark";
  }
}

/** Resolve `"system"` against `prefers-color-scheme: dark` (defaulting to `"dark"` in SSR/jsdom). */
export function resolveTheme(preference: ThemePreference): ResolvedTheme {
  if (preference !== "system") return preference;
  try {
    if (typeof globalThis.matchMedia === "function") {
      return globalThis.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
    }
  } catch {
    // Ignore restricted matchMedia environments.
  }
  return "dark";
}

/** Apply `preference` to `<meta name="color-scheme">` in `document.head`. */
export function applyTheme(preference: ThemePreference): void {
  if (typeof document === "undefined" || document.head === null) return;
  let meta = document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]');
  if (meta === null) {
    meta = document.createElement("meta");
    meta.name = "color-scheme";
    document.head.appendChild(meta);
  }
  meta.content = toMetaColorScheme(preference);
}

/** Persist `preference`, apply it to `<meta name="color-scheme">`, and notify active hooks. */
export function setThemePreference(preference: ThemePreference): void {
  try {
    globalThis.localStorage?.setItem(THEME_STORAGE_KEY, toMetaColorScheme(preference));
  } catch {
    // Continue applying in-memory even if storage is blocked.
  }
  applyTheme(preference);
  for (const listener of listeners) {
    listener(preference);
  }
}

/** Initialize `<meta name="color-scheme">` and `<html data-theme>` from `localStorage` on bootstrap. */
export function initTheme(): ThemePreference {
  const preference = getThemePreference();
  const preset = getThemePreset();
  applyTheme(preference);
  applyThemePreset(preset);
  return preference;
}

/** React hook exposing the active theme preference, resolved polarity, tactile preset, and setters. */
export function useTheme(): {
  preference: ThemePreference;
  resolvedTheme: ResolvedTheme;
  setTheme: (next: ThemePreference) => void;
  preset: ThemePreset;
  setPreset: (next: ThemePreset) => void;
} {
  const [preference, setPreference] = useState<ThemePreference>(() => getThemePreference());
  const [resolvedTheme, setResolvedTheme] = useState<ResolvedTheme>(() =>
    resolveTheme(getThemePreference()),
  );
  const [preset, setPresetState] = useState<ThemePreset>(() => getThemePreset());

  useEffect(() => {
    const syncFromPreference = (next: ThemePreference): void => {
      setPreference(next);
      setResolvedTheme(resolveTheme(next));
      applyTheme(next);
    };

    const syncFromPreset = (next: ThemePreset): void => {
      setPresetState(next);
      applyThemePreset(next);
    };

    listeners.add(syncFromPreference);
    presetListeners.add(syncFromPreset);

    const onStorage = (event: StorageEvent): void => {
      if (event.key === THEME_PRESET_STORAGE_KEY) {
        syncFromPreset(parseStoredPreset(event.newValue));
        return;
      }
      if (event.key !== null && event.key !== THEME_STORAGE_KEY) return;
      syncFromPreference(parseStoredTheme(event.newValue));
    };
    globalThis.addEventListener?.("storage", onStorage);

    let mediaQuery: MediaQueryList | null = null;
    const onMediaChange = (): void => {
      // Never mutate localStorage when OS scheme changes; only recompute resolved polarity.
      setResolvedTheme(resolveTheme(getThemePreference()));
    };
    try {
      if (typeof globalThis.matchMedia === "function") {
        mediaQuery = globalThis.matchMedia("(prefers-color-scheme: dark)");
        mediaQuery.addEventListener?.("change", onMediaChange);
      }
    } catch {
      mediaQuery = null;
    }

    return () => {
      listeners.delete(syncFromPreference);
      presetListeners.delete(syncFromPreset);
      globalThis.removeEventListener?.("storage", onStorage);
      mediaQuery?.removeEventListener?.("change", onMediaChange);
    };
  }, []);

  const setTheme = useCallback((next: ThemePreference) => {
    setThemePreference(next);
  }, []);

  const setPreset = useCallback((next: ThemePreset) => {
    setThemePreset(next);
  }, []);

  return { preference, resolvedTheme, setTheme, preset, setPreset };
}
