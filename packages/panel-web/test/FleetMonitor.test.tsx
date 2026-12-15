/**
 * The agent fleet seam: `docs/specs/m5-panel-web.md` ticket M5-T4's third acceptance criterion — the
 * Fleet Monitor telling a `ManagedAgentSession` (spawned by `panel-worker`, carrying
 * `PANEL_SESSION_ID`) apart from an `UnmanagedAgentSession` (a manual terminal `pi` reported through
 * L1 `/ipc/v1/unmanaged/heartbeat`), offering feedback and abort on the managed ones, and shouting
 * when a repository sits on a WSL `/mnt/*` mount.
 *
 * Same seam as the rest of the console (§Testing Decisions §1): the view over the real `SseStore`
 * and `PanelClient`, driven through the deterministic Mock REST + SSE transport.
 */
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ReactElement } from "react";
import { useSyncExternalStore } from "react";
import { afterEach, describe, expect, test, vi } from "vitest";

import type { AttentionCard } from "../src/api/client";
import { PanelClient } from "../src/api/client";
import type { PanelState } from "../src/api/sse_store";
import { SseStore } from "../src/api/sse_store";
import { FleetMonitor, WSL_MNT_WARNING_CODE } from "../src/views/FleetMonitor";
import type { EnvWarning } from "../src/views/FleetMonitor";
import {
  agentHeartbeat,
  attentionCard,
  briefDetail,
  briefSummary,
  projectResponse,
  wslMountWarning,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub, eventually } from "./support/mock_transport";

afterEach(() => {
  vi.useRealTimers();
  cleanup();
});

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";

/** A Hub with an empty project and whatever open cards a test needs. */
function scriptedHub(cards: AttentionCard[] = []): MockHub {
  return new MockHub()
    .reply("GET", INBOX_PATH, { cards, batches: [], generated_at_ms: 10 })
    .reply("GET", PROJECTS_PATH, [projectResponse()])
    .reply("GET", PROJECT_PATH, { project: projectResponse(), briefs: [briefSummary()] })
    .reply("GET", BRIEF_PATH, briefDetail());
}

/**
 * One environment warning in the daemon's own shape (`worktree_mgr::WslMountWarning`, which the
 * protocol does not carry yet — `docs/adr/0008`).
 */
function wslWarning(overrides: Partial<EnvWarning> = {}): EnvWarning {
  return {
    code: WSL_MNT_WARNING_CODE,
    repo_path: "/mnt/c/work/panel",
    mount_root: "/mnt/c",
    drive_letter: "c",
    wsl_kernel: true,
    message: "Git worktrees and builds on a 9P mount are an order of magnitude slower.",
    remediation: "Move the repository to a native Linux path.",
    ...overrides,
  };
}

/** A live store over `hub`, with the fleet already reported by `heartsBySession`. */
async function live(
  hub: MockHub,
  hearts: readonly unknown[] = [],
): Promise<{
  store: SseStore;
  client: PanelClient;
  streams: MockEventSourceFactory;
  state: () => PanelState;
}> {
  const streams = new MockEventSourceFactory();
  const timers = new FakeTimers();
  const client = new PanelClient({ fetch: hub.fetch });
  const store = new SseStore({
    client,
    createEventSource: (url) => streams.create(url),
    setTimeout: timers.setTimeout,
    clearTimeout: timers.clearTimeout,
    now: () => 10_000,
  });
  await store.connect();
  for (const heartbeat of hearts) {
    streams.latest?.emit("agent_telemetry", { type: "agent_telemetry", data: { heartbeat } });
  }
  if (hearts.length > 0) {
    await eventually(() => expect(Object.keys(store.getState().agentFleetById)).toHaveLength(hearts.length));
  }
  return { store, client, streams, state: () => store.getState() };
}

/**
 * Render the monitor the way the shell does: `App.tsx` subscribes to the store, so a heartbeat that
 * lands while the monitor is on screen re-renders it. The test plays that part.
 */
function renderMonitor(
  store: SseStore,
  props: Partial<Omit<Parameters<typeof FleetMonitor>[0], "state">> = {},
): ReturnType<typeof render> {
  function LiveFleet(): ReactElement {
    const state = useSyncExternalStore(
      (onChange) => store.subscribe(onChange),
      () => store.getState(),
      () => store.getState(),
    );
    return <FleetMonitor state={state} {...props} />;
  }
  return render(<LiveFleet />);
}

/** A managed worktree session: the Worker spawned it and injected `PANEL_SESSION_ID`. */
const managedHeartbeat = agentHeartbeat({
  session_id: "sess-T1",
  managed: true,
  state: "running",
  active_tool: "bash",
  reported_at_ms: 9_000,
});

/** An unmanaged terminal session: a `pi` the developer started by hand. */
const unmanagedHeartbeat = agentHeartbeat({
  session_id: "sess-terminal-7",
  managed: false,
  state: "awaiting_human",
  active_tool: null,
  reported_at_ms: 8_000,
});

/** The blocked question a managed session is waiting on, which binds it to its ticket. */
function blockedQuestionCard(): AttentionCard {
  return attentionCard({
    card_id: "card-blocked",
    kind: "stage3_blocked_question",
    ticket_id: "T1",
    answer_to: { session_id: "sess-T1", ask_id: "ask-000007" },
    question: "The integration branch conflicts with T2 — rebase or merge?",
  });
}

describe("FleetMonitor", () => {
  test("separates managed worktree sessions from unmanaged terminal sessions", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat, unmanagedHeartbeat]);

    renderMonitor(store);

    const managed = screen.getByTestId("managed-sessions");
    const unmanaged = screen.getByTestId("unmanaged-sessions");
    expect(within(managed).getByTestId("session-sess-T1")).toBeTruthy();
    expect(within(managed).queryByTestId("session-sess-terminal-7")).toBeNull();
    expect(within(unmanaged).getByTestId("session-sess-terminal-7")).toBeTruthy();
    expect(within(unmanaged).queryByTestId("session-sess-T1")).toBeNull();
    // The vocabulary is the glossary's: managed worktree agents vs manual terminal sessions.
    expect(within(managed).getByTestId("session-tag")).toHaveTextContent("Managed");
    expect(within(unmanaged).getByTestId("session-tag")).toHaveTextContent("Unmanaged · Terminal");
    // An unmanaged session is reported by the L1 bridge, and the monitor says so.
    expect(screen.getByText(/unmanaged\/heartbeat/)).toBeTruthy();
  });

  test("a managed session shows its PANEL_SESSION_ID and the ticket it is blocked on", async () => {
    const { store } = await live(scriptedHub([blockedQuestionCard()]), [managedHeartbeat]);

    renderMonitor(store);

    const row = screen.getByTestId("session-sess-T1");
    expect(screen.getByRole("columnheader", { name: "PANEL_SESSION_ID" })).toBeTruthy();
    expect(within(row).getByTestId("panel-session-id")).toHaveTextContent("sess-T1");
    expect(within(row).getByTestId("session-binding")).toHaveTextContent("Ticket T1");
    expect(within(row).getByTestId("session-tag")).toHaveTextContent("Managed · Worktree T1");
  });

  // "Open" is one rule (`sse_store::isOpenCard`, through `selectOpenCards`), so the fleet binding
  // cannot read a card as binding evidence while the Attention Inbox omits it. The Hub's projection
  // only carries `Open` cards; this is the store holding a status the inbox would not render.
  test("a card that is not open does not bind a session to its ticket", async () => {
    const resolved = attentionCard({
      card_id: "card-resolved",
      kind: "stage3_blocked_question",
      ticket_id: "T1",
      status: "resolved",
      answer_to: { session_id: "sess-T1", ask_id: "ask-000007" },
      question: "The integration branch conflicts with T2 — rebase or merge?",
    });
    const { store } = await live(scriptedHub([resolved]), [managedHeartbeat]);

    renderMonitor(store);

    const row = screen.getByTestId("session-sess-T1");
    expect(within(row).getByTestId("session-tag")).toHaveTextContent(/^Managed$/);
    expect(within(row).getByTestId("session-binding")).toHaveTextContent("—");
  });

  test("a managed session inside Stage 2 is bound to its proposal round", async () => {    const roundCard = attentionCard({
      card_id: "card-round",
      kind: "stage2_spec_gate",
      proposal_round: 2,
      answer_to: { session_id: "sess-stage2", ask_id: null },
    });
    const stage2 = agentHeartbeat({ session_id: "sess-stage2", managed: true, state: "running" });
    const { store } = await live(scriptedHub([roundCard]), [stage2]);

    renderMonitor(store);

    const row = screen.getByTestId("session-sess-stage2");
    expect(within(row).getByTestId("session-binding")).toHaveTextContent("Stage 2 round 2");
    expect(within(row).getByTestId("session-tag")).toHaveTextContent("Managed · Stage 2 round 2");
  });

  test("Inject Feedback hands the text to the session, once, and surfaces status feedback", async () => {
    const user = userEvent.setup();
    const onInjectFeedback = vi.fn(async () => undefined);
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store, { onInjectFeedback });
    await user.click(screen.getByRole("button", { name: /inject feedback/i }));
    await user.type(screen.getByLabelText(/feedback for sess-T1/i), "rebase onto integration, keep both");
    await user.click(screen.getByRole("button", { name: /send feedback/i }));

    await waitFor(() => expect(onInjectFeedback).toHaveBeenCalledTimes(1));
    expect(onInjectFeedback).toHaveBeenCalledWith(
      { session_id: "sess-T1", managed: true },
      "rebase onto integration, keep both",
    );
    // The composer closes and reports success once the feedback is away.
    await eventually(() => expect(screen.queryByLabelText(/feedback for sess-T1/i)).toBeNull());
    expect(screen.getByTestId("session-status-sess-T1")).toHaveTextContent(/Feedback sent to sess-T1/);
  });

  test("Abort Session requires confirmation before calling the Hub, and Cancel leaves the session running", async () => {
    const user = userEvent.setup();
    const onAbortSession = vi.fn(async () => undefined);
    const { store } = await live(scriptedHub(), [managedHeartbeat, unmanagedHeartbeat]);

    renderMonitor(store, { onAbortSession });
    const managed = screen.getByTestId("managed-sessions");
    await user.click(within(managed).getByRole("button", { name: /abort session/i }));

    // First click opens inline confirmation without firing abort yet.
    expect(screen.getByTestId("abort-confirm-sess-T1")).toBeTruthy();
    expect(onAbortSession).not.toHaveBeenCalled();

    // Cancel closes the confirmation safely.
    await user.click(within(managed).getByRole("button", { name: /^cancel$/i }));
    expect(screen.queryByTestId("abort-confirm-sess-T1")).toBeNull();
    expect(onAbortSession).not.toHaveBeenCalled();

    // Confirming fires abort and shows status feedback.
    await user.click(within(managed).getByRole("button", { name: /abort session/i }));
    await user.click(within(managed).getByRole("button", { name: /confirm abort/i }));

    await waitFor(() => expect(onAbortSession).toHaveBeenCalledTimes(1));
    expect(onAbortSession).toHaveBeenCalledWith({ session_id: "sess-T1", managed: true });
    expect(await screen.findByTestId("session-status-sess-T1")).toHaveTextContent(
      /Abort requested for sess-T1/,
    );
    // An unmanaged terminal session is not the console's to kill.
    const unmanaged = screen.getByTestId("unmanaged-sessions");
    expect(within(unmanaged).queryByRole("button", { name: /abort session/i })).toBeNull();
  });

  test("surfaces clear error alerts when Inject Feedback or Abort Session fails", async () => {
    const user = userEvent.setup();
    const onAbortSession = vi.fn(async () => {
      throw new Error("worker is offline");
    });
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store, { onAbortSession });
    await user.click(screen.getByRole("button", { name: /abort session/i }));
    await user.click(screen.getByRole("button", { name: /confirm abort/i }));

    expect(await screen.findByTestId("session-error-sess-T1")).toHaveTextContent("worker is offline");
  });

  test("renders Unmanaged · Terminal <cwd> when cwd is reported and falls back when absent", async () => {
    const withCwd = agentHeartbeat({
      session_id: "sess-cwd",
      managed: false,
      state: "running",
      cwd: "/home/dev/panel",
      reported_at_ms: 9_500,
    });
    const withoutCwd = agentHeartbeat({
      session_id: "sess-nocwd",
      managed: false,
      state: "running",
      cwd: null,
      reported_at_ms: 9_000,
    });
    const { store } = await live(scriptedHub(), [withCwd, withoutCwd]);

    renderMonitor(store);

    expect(
      within(screen.getByTestId("session-sess-cwd")).getByTestId("session-tag"),
    ).toHaveTextContent("Unmanaged · Terminal /home/dev/panel");
    expect(
      within(screen.getByTestId("session-sess-nocwd")).getByTestId("session-tag"),
    ).toHaveTextContent(/^Unmanaged · Terminal$/);
  });

  test("renders the WSL /mnt/* banner directly from state.workerWarnings", async () => {
    const { store, streams } = await live(scriptedHub(), [managedHeartbeat]);
    renderMonitor(store);
    expect(screen.queryByTestId("wsl-warning")).toBeNull();

    streams.latest?.emit("worker_warning", {
      type: "worker_warning",
      data: { worker_id: "worker-1", warning: wslMountWarning({ repo_path: "/mnt/d/src/app", mount_root: "/mnt/d", drive_letter: "d" }) },
    });

    const banner = await screen.findByTestId("wsl-warning");
    expect(banner).toHaveTextContent("/mnt/d/src/app");
    expect(banner).toHaveTextContent("/mnt/d");
  });

  test("refreshes heartbeat age labels every 30s and clears its interval on unmount", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat]);
    vi.useFakeTimers();
    const clearSpy = vi.spyOn(globalThis, "clearInterval");
    let currentNow = 15_000;

    const { unmount } = renderMonitor(store, { now: () => currentNow });
    expect(screen.getByTestId("session-age-sess-T1")).toHaveTextContent("6 s ago");

    currentNow = 75_000;
    await act(async () => {
      vi.advanceTimersByTime(30_000);
    });
    expect(screen.getByTestId("session-age-sess-T1")).toHaveTextContent("1 min ago");

    unmount();
    expect(clearSpy).toHaveBeenCalled();
    clearSpy.mockRestore();
  });

  test("the session controls say so when the console has no way to reach the Worker yet", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store);

    expect(screen.getByTestId("fleet-actions-unavailable")).toBeTruthy();
    expect(screen.getByRole("button", { name: /abort session/i })).toBeDisabled();
    expect(screen.getByRole("button", { name: /inject feedback/i })).toBeDisabled();
  });

  test("a warning with another daemon code raises no banner even on a /mnt path", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store, { warnings: [wslWarning({ code: "disk_pressure" })] });

    expect(screen.queryByRole("alert")).toBeNull();
  });

  test("a WSL /mnt mount is a prominent warning banner", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store, { warnings: [wslWarning()] });

    const banner = screen.getByRole("alert");
    expect(banner).toHaveTextContent("/mnt/c/work/panel");
    expect(banner).toHaveTextContent("/mnt/c");
    expect(banner).toHaveTextContent(/9P/);
  });

  test("a repository on a native Linux path raises no banner", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store, {
      warnings: [
        wslWarning({ repo_path: "/home/dev/panel", mount_root: "", message: "native path" }),
      ],
    });

    expect(screen.queryByRole("alert")).toBeNull();
  });

  test("a session the Worker reports as ended leaves the fleet", async () => {
    const { store, streams } = await live(scriptedHub(), [managedHeartbeat, unmanagedHeartbeat]);
    renderMonitor(store);
    expect(screen.getByTestId("session-sess-terminal-7")).toBeTruthy();

    streams.latest?.emit("session_ended", {
      type: "session_ended",
      data: { event: { session_id: "sess-terminal-7", managed: false, final_state: "completed" } },
    });

    await eventually(() => expect(screen.queryByTestId("session-sess-terminal-7")).toBeNull());
    expect(screen.getByTestId("session-sess-T1")).toBeTruthy();
  });

  test("an idle fleet says so rather than rendering two empty tables", async () => {
    const { store } = await live(scriptedHub());

    renderMonitor(store);

    expect(screen.getByText(/no agent session is reporting/i)).toBeTruthy();
  });

  test("an age is read from the heartbeat's reported time", async () => {
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    // Six seconds after the heartbeat: past the shared "just now" band, so the ladder speaks.
    renderMonitor(store, { now: () => 15_000 });

    expect(screen.getByTestId("session-age-sess-T1")).toHaveTextContent("6 s ago");
  });

  test("Abort Session uses a native <dialog> that focuses Cancel and dismisses on Esc/cancel", async () => {
    const user = userEvent.setup();
    const onAbortSession = vi.fn();
    const { store } = await live(scriptedHub(), [managedHeartbeat]);

    renderMonitor(store, { onAbortSession });

    await user.click(screen.getByRole("button", { name: /abort session/i }));
    const dialog = screen.getByTestId("abort-confirm-sess-T1");
    expect(dialog.tagName).toBe("DIALOG");
    expect(dialog.hasAttribute("open")).toBe(true);
    expect(dialog.getAttribute("role")).toBeNull();
    expect(document.activeElement).toBe(within(dialog).getByRole("button", { name: /^cancel$/i }));

    act(() => {
      dialog.dispatchEvent(new Event("cancel", { cancelable: true }));
    });
    expect(screen.queryByTestId("abort-confirm-sess-T1")).toBeNull();
    expect(onAbortSession).not.toHaveBeenCalled();
  });

  test("enables Send Message for unmanaged pi sessions while keeping OpenCode/Antigravity read-only and Abort disabled", async () => {
    const user = userEvent.setup();
    const onInjectFeedback = vi.fn(async () => undefined);
    const piUnmanaged = agentHeartbeat({
      session_id: "unm-pi-1",
      managed: false,
      agent_kind: "pi",
      state: "idle",
      cwd: "<HOME>/proj-pi",
      reported_at_ms: 1_732_000_002_000,
    });
    const ocUnmanaged = agentHeartbeat({
      session_id: "unm-oc-1",
      managed: false,
      agent_kind: "opencode",
      state: "idle",
      cwd: "<HOME>/proj-oc",
      reported_at_ms: 1_732_000_003_000,
    });

    const { store } = await live(scriptedHub(), [piUnmanaged, ocUnmanaged]);
    renderMonitor(store, { onInjectFeedback });

    const unmanaged = screen.getByTestId("unmanaged-sessions");
    expect(within(unmanaged).queryByRole("button", { name: /abort session/i })).toBeNull();

    expect(screen.queryByTestId("unmanaged-send-message-unm-oc-1")).toBeNull();

    const piBtn = screen.getByTestId("unmanaged-send-message-unm-pi-1");
    expect(piBtn).not.toBeDisabled();
    await user.click(piBtn);

    const row = screen.getByTestId("session-unm-pi-1");
    await user.type(within(row).getByRole("textbox"), "Summarize findings");
    await user.click(within(row).getByRole("button", { name: /send feedback/i }));

    await waitFor(() => expect(onInjectFeedback).toHaveBeenCalledTimes(1));
    expect(onInjectFeedback).toHaveBeenCalledWith(
      { session_id: "unm-pi-1", managed: false },
      "Summarize findings",
    );
  });
});
