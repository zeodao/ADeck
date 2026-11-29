/**
 * The shell's navigation seam: ticket M5-T4 owns `App.tsx` for navigation, so every M5 view has to
 * be reachable from the signed-in frame — the Attention Inbox (M5-T2), the Spec Studio (M5-T3), the
 * Pipeline DAG Board and the Fleet Monitor (M5-T4) beside the Worker token console (M5-T1).
 *
 * M5-T2 and M5-T3 land in parallel on their own branches, so the shell resolves their module paths
 * at build time and shows an explanatory pane when one is not in the tree yet; these tests assert
 * reachability, never the presence of a particular view.
 */
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { App } from "../src/App";
import { PanelClient } from "../src/api/client";
import { SseStore } from "../src/api/sse_store";
import { briefDetail, briefSummary, projectResponse } from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

afterEach(cleanup);

const SESSION_PATH = "/api/v1/auth/session";
const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";
const TOKENS_PATH = "/api/v1/admin/worker-tokens";

/** A signed-in Hub with one project, one brief and no Worker registered yet. */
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
    .reply("GET", TOKENS_PATH, { workers: [] });
}

/** Render the shell over `hub`. */
async function renderApp(): Promise<void> {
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
}

describe("App navigation", () => {
  test("every M5 view is reachable from the signed-in shell", async () => {
    const user = userEvent.setup();
    await renderApp();

    const nav = screen.getByRole("navigation", { name: /views/i });
    for (const name of [
      /attention inbox/i,
      /spec studio/i,
      /pipeline dag/i,
      /fleet monitor/i,
      /worker tokens/i,
    ]) {
      expect(screen.getByRole("button", { name })).toBeTruthy();
    }
    expect(nav).toBeTruthy();

    const panes: [RegExp, string][] = [
      [/attention inbox/i, "pane-inbox"],
      [/spec studio/i, "pane-spec-studio"],
      [/pipeline dag/i, "pane-pipeline-dag"],
      [/fleet monitor/i, "pane-fleet"],
      [/worker tokens/i, "pane-tokens"],
    ];
    for (const [label, pane] of panes) {
      await user.click(screen.getByRole("button", { name: label }));
      expect(await screen.findByTestId(pane)).toBeTruthy();
    }
  });

  test("the Worker token console stays the landing pane, so a signed-in reload shows a working screen", async () => {
    await renderApp();

    expect(await screen.findByTestId("pane-tokens")).toBeTruthy();
    expect(screen.queryByTestId("pane-inbox")).toBeNull();
  });

  test("the DAG board and the fleet monitor are driven by the live store", async () => {
    const user = userEvent.setup();
    await renderApp();

    await user.click(screen.getByRole("button", { name: /pipeline dag/i }));
    expect(await screen.findByTestId("pane-pipeline-dag")).toHaveTextContent(
      /no ticket dag has been frozen yet/i,
    );

    await user.click(screen.getByRole("button", { name: /fleet monitor/i }));
    expect(await screen.findByTestId("pane-fleet")).toHaveTextContent(/no agent session is reporting/i);
  });
});
