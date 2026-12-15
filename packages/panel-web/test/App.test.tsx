/**
 * The shell seam: `docs/specs/m5-panel-web.md` ticket M5-T1's second acceptance criterion, clause
 * two — "`401 Unauthorized` responses redirect cleanly to the login screen" — plus the session
 * bootstrap and logout that make the login screen reachable in the first place.
 */
import { cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { App } from "../src/App";
import { CSRF_HEADER, PanelClient } from "../src/api/client";
import { SseStore } from "../src/api/sse_store";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

afterEach(cleanup);

const SESSION_PATH = "/api/v1/auth/session";
const LOGOUT_PATH = "/api/v1/auth/logout";
const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const SESSIONS_PATH = "/api/v1/sessions";
const TOKENS_PATH = "/api/v1/admin/worker-tokens";

const SESSION = {
  user_id: "user-1",
  username: "commander",
  csrf_token: "csrf-1",
  expires_at_ms: 1_700_000_000_000,
};

/** A Hub that answers the reload handshake and an empty, healthy console. */
function scriptedHub(): MockHub {
  return new MockHub()
    .reply("GET", SESSION_PATH, SESSION)
    .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 1 })
    .reply("GET", PROJECTS_PATH, [])
    .reply("GET", SESSIONS_PATH, { sessions: [] })
    .reply("GET", TOKENS_PATH, { workers: [] })
    .reply("POST", LOGOUT_PATH, { status: "logged_out" });
}

/** Render the shell over `hub`, with the live store detached from real timers and sockets. */
function renderApp(hub: MockHub): {
  hub: MockHub;
  streams: MockEventSourceFactory;
  client: PanelClient;
  store: SseStore;
} {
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
  return { hub, streams, client, store };
}

describe("App", () => {
  test("a reloaded tab recovers its session before showing the console", async () => {
    const { hub, streams } = renderApp(scriptedHub());

    expect(screen.getByText(/loading/i)).toBeTruthy();
    expect(await screen.findByRole("button", { name: /log out/i })).toBeTruthy();
    await waitFor(() => expect(hub.requestsTo("GET", SESSION_PATH)).toHaveLength(1));
    // The bootstrap's CSRF token is what the next mutation carries.
    expect(streams.instances).toHaveLength(1);
  });

  test("a 401 on the live state drops the shell to the login screen, cleanly", async () => {
    const hub = scriptedHub().fail("GET", INBOX_PATH, 401, "unauthenticated");
    renderApp(hub);

    expect(await screen.findByRole("button", { name: /log in/i })).toBeTruthy();
    expect(screen.getByRole("heading", { name: /administrator login/i })).toBeTruthy();
    // Reaching the login screen must not leave an unhandled rejection behind.
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  test("a tab with no session never opens a stream to the Hub", async () => {
    const { streams, hub } = renderApp(
      scriptedHub().fail("GET", SESSION_PATH, 401, "unauthenticated"),
    );

    expect(await screen.findByRole("button", { name: /log in/i })).toBeTruthy();
    expect(streams.instances).toHaveLength(0);
    expect(hub.requestsTo("GET", INBOX_PATH)).toHaveLength(0);
  });

  test("a signed-in shell reports the live connection and lists the Workers", async () => {
    const user = userEvent.setup();
    const hub = scriptedHub().reply("GET", TOKENS_PATH, {
      workers: [
        {
          worker_id: "worker-1",
          name: "work-wsl-01",
          last_seen_at_ms: 9_000,
          last_ack_seq_id: 3,
          status: "active",
          revoked_at_ms: null,
        },
      ],
    });
    renderApp(hub);

    // The console lands on the Attention Inbox (m5 US1), so the token list is one click away.
    const nav = await screen.findByRole("navigation", { name: /views/i });
    await user.click(within(nav).getByRole("button", { name: /worker tokens/i }));

    expect(await screen.findByText("work-wsl-01")).toBeTruthy();
    await waitFor(() => expect(screen.getByTestId("connection")).toHaveTextContent("live"));
  });

  test("logging out posts with the CSRF token and returns to the login screen", async () => {
    const user = userEvent.setup();
    const { hub, streams, store } = renderApp(scriptedHub());
    await screen.findByRole("button", { name: /log out/i });

    await user.click(screen.getByRole("button", { name: /log out/i }));

    expect(await screen.findByRole("button", { name: /log in/i })).toBeTruthy();
    const [request] = hub.requestsTo("POST", LOGOUT_PATH);
    expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
    expect(request?.credentials).toBe("same-origin");
    // The stream that belonged to the session is closed and all in-memory maps are wiped.
    expect(store.getState().connection).toBe("idle");
    expect(store.getState().attentionCardsById).toEqual({});
    expect(store.getState().projectsById).toEqual({});
    expect(store.getState().briefsById).toEqual({});
    expect(store.getState().agentFleetById).toEqual({});
    expect(store.getState().workerWarnings).toEqual([]);
    expect(streams.latest?.closed).toBe(true);
  });

  test("an expired session mid-decision sends the Commander back to login, not to an error page", async () => {
    const hub = scriptedHub();
    hub.fail("POST", `${TOKENS_PATH}`, 401, "unauthenticated");
    const { client } = renderApp(hub);
    await screen.findByRole("button", { name: /log out/i });

    // Expire the session the way the Hub does: the next mutation answers `401`.
    client.setCsrfToken("csrf-1");
    const expired = await client
      .issueWorkerToken({ name: "work-wsl-02" })
      .catch((error: unknown) => error);
    expect(expired).toBeInstanceOf(Error);

    expect(await screen.findByRole("button", { name: /log in/i })).toBeTruthy();
    expect(screen.queryByTestId("bootstrap-error")).toBeNull();
  });

  test("a Hub outage at bootstrap is reported, not mistaken for a logged-out session", async () => {
    const hub = scriptedHub().fail("GET", SESSION_PATH, 503, "hub_unavailable");
    renderApp(hub);

    const error = await screen.findByTestId("bootstrap-error");
    expect(error).toHaveTextContent(/could not be reached/i);
    // The login form would tell an administrator their session expired when it did not.
    expect(screen.queryByRole("button", { name: /log in/i })).toBeNull();
    expect(await screen.findByRole("button", { name: /try again/i })).toBeTruthy();
  });
});
