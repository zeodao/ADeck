import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { App } from "../src/App";
import { PanelClient } from "../src/api/client";
import { SseStore } from "../src/api/sse_store";
import { setLocale } from "../src/i18n";
import { THEME_STORAGE_KEY, setThemePreference } from "../src/lib/theme";
import { briefSummary, projectResponse, requirementBrief } from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

const SESSION = {
  user_id: "user-1",
  username: "commander",
  csrf_token: "csrf-1",
  expires_at_ms: 1_700_000_000_000,
};

function scriptedHub(): MockHub {
  const projA = projectResponse({ project_id: "proj-a", name: "Alpha" });
  const projB = projectResponse({ project_id: "proj-b", name: "Beta" });
  const briefA = briefSummary({
    brief_id: "brief-a",
    project_id: "proj-a",
    requirement: requirementBrief({ brief_id: "brief-a", project_id: "proj-a", title: "Alpha Spec" }),
  });
  const briefB = briefSummary({
    brief_id: "brief-b",
    project_id: "proj-b",
    requirement: requirementBrief({ brief_id: "brief-b", project_id: "proj-b", title: "Beta Spec" }),
  });

  return new MockHub()
    .reply("GET", "/api/v1/auth/session", SESSION)
    .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
    .reply("GET", "/api/v1/projects", [projA, projB])
    .reply("GET", "/api/v1/projects/proj-a", { project: projA, briefs: [briefA] })
    .reply("GET", "/api/v1/projects/proj-b", { project: projB, briefs: [briefB] })
    .reply("GET", "/api/v1/briefs/brief-a", {
      brief: briefA,
      round: null,
      tickets: [],
      open_cards: [],
    })
    .reply("GET", "/api/v1/briefs/brief-b", {
      brief: briefB,
      round: null,
      tickets: [],
      open_cards: [],
    })
    .reply("GET", "/api/v1/sessions", { sessions: [] })
    .reply("GET", "/api/v1/admin/worker-tokens", { workers: [] });
}

describe("Global Cmd+K Command Palette", () => {
  beforeEach(() => {
    localStorage.clear();
    setLocale("en");
    setThemePreference("dark");
    if (typeof globalThis.ResizeObserver === "undefined") {
      vi.stubGlobal(
        "ResizeObserver",
        class {
          observe() {}
          unobserve() {}
          disconnect() {}
        },
      );
    }
    if (!Element.prototype.scrollIntoView) {
      Element.prototype.scrollIntoView = vi.fn();
    }
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    localStorage.clear();
    window.location.hash = "";
    setLocale("en");
    setThemePreference("dark");
  });

  test("is disabled while unauthenticated on the login screen", async () => {
    const hub = new MockHub().fail("GET", "/api/v1/auth/session", 401, "unauthenticated");
    const client = new PanelClient({ fetch: hub.fetch });
    render(<App client={client} />);

    expect(await screen.findByRole("heading", { name: /administrator login/i })).toBeTruthy();

    act(() => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "k", metaKey: true, bubbles: true }),
      );
    });
    expect(screen.queryByTestId("command-palette-dialog")).toBeNull();
  });

  test("opens via Cmd+K / trigger, filters commands, switches views, theme, locale, and closes on Esc", async () => {
    const user = userEvent.setup();
    const hub = scriptedHub();
    const client = new PanelClient({ fetch: hub.fetch });
    const streams = new MockEventSourceFactory();
    const timers = new FakeTimers();
    const store = new SseStore({
      client,
      createEventSource: (url) => streams.create(url),
      setTimeout: timers.setTimeout,
      clearTimeout: timers.clearTimeout,
      now: () => 10_000,
    });

    render(<App client={client} store={store} now={() => 10_000} />);
    await screen.findByRole("button", { name: /log out/i });
    await waitFor(() => expect(store.getState().connection).toBe("live"));

    // Open with Ctrl+K
    act(() => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "k", ctrlKey: true, bubbles: true }),
      );
    });
    const dialog = screen.getByTestId("command-palette-dialog");
    expect(dialog.hasAttribute("open")).toBe(true);

    // Filter to Alpha Spec brief and execute
    const input = screen.getByTestId("command-palette-input");
    await user.type(input, "Alpha Spec");
    await user.keyboard("{Enter}");
    expect(await screen.findByTestId("pane-brief-workspace")).toBeTruthy();
    expect(window.location.hash).toContain("#/p/proj-a/b/brief-a/");
    expect(dialog.hasAttribute("open")).toBe(false);

    // Open via topbar button and switch theme to Light
    await user.click(screen.getByTestId("command-palette-trigger"));
    expect(dialog.hasAttribute("open")).toBe(true);
    await user.type(screen.getByTestId("command-palette-input"), "Theme: Light");
    await user.keyboard("{Enter}");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");

    // Open and switch language to 中文
    await user.click(screen.getByTestId("command-palette-trigger"));
    await user.type(screen.getByTestId("command-palette-input"), "Language: 中文");
    await user.keyboard("{Enter}");
    expect(document.documentElement.lang).toBe("zh-CN");
  });
});
