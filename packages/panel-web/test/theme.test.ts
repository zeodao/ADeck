import { act, cleanup, render, screen } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  THEME_PRESET_STORAGE_KEY,
  THEME_STORAGE_KEY,
  getThemePreference,
  getThemePreset,
  initTheme,
  setThemePreference,
  setThemePreset,
  useTheme,
} from "../src/lib/theme";

function ThemeProbe() {
  const { preference, resolvedTheme, setTheme } = useTheme();
  return createElement(
    "div",
    null,
    createElement("span", { "data-testid": "pref" }, preference),
    createElement("span", { "data-testid": "resolved" }, resolvedTheme),
    createElement("button", { type: "button", onClick: () => setTheme("light") }, "Light"),
    createElement("button", { type: "button", onClick: () => setTheme("dark") }, "Dark"),
    createElement("button", { type: "button", onClick: () => setTheme("system") }, "System"),
  );
}

describe("theme controller", () => {
  beforeEach(() => {
    localStorage.clear();
    document.head.innerHTML = '<meta name="color-scheme" content="light dark">';
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  test("defaults to Dark-first when localStorage has no entry", () => {
    expect(getThemePreference()).toBe("dark");
    initTheme();
    const meta = document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]');
    expect(meta?.content).toBe("dark");
  });

  test("switches between dark, light, and system with localStorage persistence", () => {
    render(createElement(ThemeProbe));
    expect(screen.getByTestId("pref")).toHaveTextContent("dark");

    act(() => {
      screen.getByRole("button", { name: "Light" }).click();
    });
    expect(screen.getByTestId("pref")).toHaveTextContent("light");
    expect(screen.getByTestId("resolved")).toHaveTextContent("light");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("light");

    act(() => {
      screen.getByRole("button", { name: "System" }).click();
    });
    expect(screen.getByTestId("pref")).toHaveTextContent("system");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light dark");
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("light dark");
  });

  test("syncs across browser tabs via window storage events", () => {
    render(createElement(ThemeProbe));
    expect(screen.getByTestId("pref")).toHaveTextContent("dark");

    act(() => {
      localStorage.setItem(THEME_STORAGE_KEY, "light");
      window.dispatchEvent(
        new StorageEvent("storage", {
          key: THEME_STORAGE_KEY,
          newValue: "light",
        }),
      );
    });

    expect(screen.getByTestId("pref")).toHaveTextContent("light");
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("light");
  });

  test("does not erase stored override when OS prefers-color-scheme changes", () => {
    let mediaHandler: ((event: MediaQueryListEvent) => void) | undefined;
    let matches = false;
    vi.stubGlobal("matchMedia", () => ({
      get matches() {
        return matches;
      },
      media: "(prefers-color-scheme: dark)",
      addEventListener: (_event: string, listener: (e: MediaQueryListEvent) => void) => {
        mediaHandler = listener;
      },
      removeEventListener: vi.fn(),
    }));

    setThemePreference("system");
    render(createElement(ThemeProbe));
    expect(screen.getByTestId("resolved")).toHaveTextContent("light");

    act(() => {
      matches = true;
      mediaHandler?.({ matches: true } as MediaQueryListEvent);
    });
    expect(screen.getByTestId("resolved")).toHaveTextContent("dark");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light dark");
  });

  test("applies and persists tactile theme presets synced with color-scheme polarity", () => {
    delete document.documentElement.dataset.theme;
    expect(getThemePreset()).toBe("default");

    setThemePreset("obsidian");
    expect(localStorage.getItem(THEME_PRESET_STORAGE_KEY)).toBe("obsidian");
    expect(document.documentElement.dataset.theme).toBe("obsidian");
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("dark");

    setThemePreset("porcelain");
    expect(localStorage.getItem(THEME_PRESET_STORAGE_KEY)).toBe("porcelain");
    expect(document.documentElement.dataset.theme).toBe("porcelain");
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("light");

    setThemePreset("carbon");
    expect(document.documentElement.dataset.theme).toBe("carbon");
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("dark");

    initTheme();
    expect(document.documentElement.dataset.theme).toBe("carbon");

    setThemePreset("default");
    expect(document.documentElement.dataset.theme).toBeUndefined();
  });
});
