/**
 * Shell navigation seam: hash routing, Project -> Brief tree, Topbar breadcrumb,
 * Attention Inbox Inspect deep-linking, and route redirection rules.
 */
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { App } from "../src/App";
import { PanelClient } from "../src/api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_STAGE3_COLD_RESUME,
} from "../src/api/hub_rest";
import { SseStore } from "../src/api/sse_store";
import { setLocale } from "../src/i18n";
import { setThemePreference } from "../src/lib/theme";
import { targetStageForCard } from "../src/views/AttentionInbox";
import {
  acceptanceBundle,
  attentionCard,
  briefDetail,
  briefSummary,
  projectResponse,
  requirementBrief,
  ticketResponse,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

afterEach(() => {
  localStorage.clear();
  window.location.hash = "";
  setLocale("en");
  setThemePreference("dark");
  cleanup();
});

const SESSION_PATH = "/api/v1/auth/session";
const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";
const SESSIONS_PATH = "/api/v1/sessions";
const TOKENS_PATH = "/api/v1/admin/worker-tokens";

function scriptedHub(): MockHub {
  return new MockHub()
    .reply("GET", SESSION_PATH, {
      user_id: "user-1",
      username: "commander",
      csrf_token: "csrf-1",
      expires_at_ms: 1_700_000_000_000,
    })
    .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 10 })
    .reply("GET", PROJECTS_PATH, [projectResponse()])
    .reply("GET", PROJECT_PATH, { project: projectResponse(), briefs: [briefSummary()] })
    .reply("GET", BRIEF_PATH, briefDetail())
    .reply("GET", SESSIONS_PATH, { sessions: [] })
    .reply("GET", TOKENS_PATH, { workers: [] });
}

async function renderApp(hub: MockHub = scriptedHub()): Promise<{
  store: SseStore;
  streams: MockEventSourceFactory;
}> {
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
  return { store, streams };
}

describe("App navigation & hash routing", () => {
  test("global views (Inbox, Fleet, Tokens) and Project -> Brief tree are reachable", async () => {
    const user = userEvent.setup();
    await renderApp();

    const nav = screen.getByRole("navigation", { name: /views/i });
    expect(within(nav).getByRole("button", { name: /attention inbox/i })).toBeTruthy();
    expect(within(nav).getByRole("button", { name: /fleet monitor/i })).toBeTruthy();
    expect(within(nav).getByRole("button", { name: /worker tokens/i })).toBeTruthy();

    await user.click(within(nav).getByRole("button", { name: /fleet monitor/i }));
    expect(await screen.findByTestId("pane-fleet")).toBeTruthy();
    expect(window.location.hash).toBe("#/fleet");

    await user.click(within(nav).getByRole("button", { name: /worker tokens/i }));
    expect(await screen.findByTestId("pane-tokens")).toBeTruthy();
    expect(window.location.hash).toBe("#/tokens");

    const treeItem = screen.getByTestId("brief-tree-item-brief-1");
    await user.click(treeItem);
    expect(await screen.findByTestId("pane-brief-workspace")).toBeTruthy();
    expect(window.location.hash).toBe("#/p/project-1/b/brief-1/specify");
    expect(treeItem.getAttribute("aria-current")).toBe("page");
    expect(screen.getByTestId("topbar-breadcrumb").textContent).toContain("panel");
  });

  test("keeps deep link on initial render when hash points to a valid brief stage", async () => {
    window.location.hash = "#/p/project-1/b/brief-1/specify";
    await renderApp();
    expect(await screen.findByTestId("pane-brief-workspace")).toBeTruthy();
    expect(window.location.hash).toBe("#/p/project-1/b/brief-1/specify");
  });

  test("redirects unreached stages back to brief's current stage and missing briefs to #/inbox", async () => {
    window.location.hash = "#/p/project-1/b/brief-1/accept";
    await renderApp();
    await waitFor(() => expect(window.location.hash).toBe("#/p/project-1/b/brief-1/specify"));

    act(() => {
      window.location.hash = "#/p/project-1/b/does-not-exist/specify";
      window.dispatchEvent(new HashChangeEvent("hashchange"));
    });
    await waitFor(() => expect(window.location.hash).toBe("#/inbox"));
    expect(screen.getByRole("alert")).toBeTruthy();
  });

  test("new brief route opens Stage 1 and auto-navigates when the new brief arrives", async () => {
    const user = userEvent.setup();
    const { streams } = await renderApp();

    await user.click(screen.getByTestId("new-brief-link-project-1"));
    expect(window.location.hash).toBe("#/p/project-1/new");
    expect(await screen.findByTestId("pane-new-brief")).toBeTruthy();

    act(() => {
      streams.latest?.emit("brief_created", {
        type: "brief_created",
        data: {
          brief: briefSummary({
            brief_id: "brief-2",
            project_id: "project-1",
            stage: "specify",
            requirement: requirementBrief({ brief_id: "brief-2", title: "Second Brief" }),
          }),
        },
      });
    });

    await waitFor(() => expect(window.location.hash).toBe("#/p/project-1/b/brief-2/specify"));
  });

  test("Inspect jumps to exact stage for Stage 2, Stage 3 recovery, and Stage 4 offer cards", async () => {
    const user = userEvent.setup();
    const stage2Card = attentionCard({
      card_id: "c-s2",
      kind: "stage2_spec_gate",
      brief_id: "brief-1",
      project_id: "project-1",
    });
    const stage3Card = attentionCard({
      card_id: "c-s3",
      kind: "degraded_recovery",
      brief_id: "brief-1",
      project_id: "project-1",
      options: [{ option_id: CARD_OPTION_STAGE3_COLD_RESUME, label: "Resume", description: "r" }],
    });
    const stage4Card = attentionCard({
      card_id: "c-s4",
      kind: "degraded_recovery",
      brief_id: "brief-1",
      project_id: "project-1",
      options: [{ option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "m" }],
    });

    expect(targetStageForCard(stage2Card)).toBe("specify");
    expect(targetStageForCard(stage3Card)).toBe("implement");
    expect(targetStageForCard(stage4Card)).toBe("accept");

    const hub = scriptedHub()
      .reply("GET", INBOX_PATH, { cards: [stage4Card], batches: [], generated_at_ms: 10 })
      .reply("GET", PROJECT_PATH, {
        project: projectResponse(),
        briefs: [briefSummary({ stage: "accept" })],
      })
      .reply("GET", BRIEF_PATH, {
        ...briefDetail({ tickets: [ticketResponse({ status: "succeeded" })] }),
        brief: briefSummary({ stage: "accept" }),
      })
      .reply("GET", "/api/v1/briefs/brief-1/acceptance-bundle", {
        bundle: acceptanceBundle({ brief_id: "brief-1" }),
      });

    await renderApp(hub);
    await user.click(await screen.findByTestId("inspect-card-c-s4"));
    await waitFor(() => expect(window.location.hash).toBe("#/p/project-1/b/brief-1/accept"));
  });

  test("shows empty-project guidance in sidebar when no projects exist", async () => {
    const emptyHub = new MockHub()
      .reply("GET", SESSION_PATH, {
        user_id: "user-1",
        username: "commander",
        csrf_token: "csrf-1",
        expires_at_ms: 1_700_000_000_000,
      })
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", PROJECTS_PATH, [])
      .reply("GET", SESSIONS_PATH, { sessions: [] })
      .reply("GET", TOKENS_PATH, { workers: [] });

    await renderApp(emptyHub);
    expect(screen.getByTestId("sidebar-empty-projects")).toBeTruthy();
  });
});
