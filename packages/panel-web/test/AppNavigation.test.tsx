/**
 * The shell's navigation seam: `App.tsx` owns navigation, so every M5 view has to be reachable from
 * the signed-in frame — the Attention Inbox (M5-T2), the Spec Studio (M5-T3), the Pipeline DAG Board
 * and the Fleet Monitor (M5-T4) beside the Worker token console (M5-T1).
 *
 * The shell imports every view statically and gives each one its own props interface (m5 US15: a
 * prop mismatch must fail `pnpm --filter panel-web typecheck`), so these tests assert both
 * reachability *and* what the shell feeds the view it renders: the requirement the Spec Studio is
 * scoped by, the Stage 3 card that reaches the inbox, and the Stage 4 bundle the board reviews.
 */
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { App } from "../src/App";
import { PanelClient } from "../src/api/client";
import { SseStore } from "../src/api/sse_store";
import {
  acceptanceBundle,
  attentionCard,
  briefDetail,
  briefSummary,
  projectResponse,
  ticketResponse,
} from "./support/fixtures";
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

  test("the Attention Inbox is the landing pane, so a reload opens on the top decision", async () => {
    await renderApp();

    // `docs/specs/m5-panel-web.md` US1, GLOSSARY §5 and docs/architecture.md: the inbox lands first.
    expect(await screen.findByTestId("pane-inbox")).toBeTruthy();
    expect(screen.getByRole("button", { name: /attention inbox/i })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.queryByTestId("pane-tokens")).toBeNull();
  });

  test("the Spec Studio renders the requirement the shell selected", async () => {
    const user = userEvent.setup();
    await renderApp();

    await user.click(screen.getByRole("button", { name: /spec studio/i }));

    // Stage 2 for the brief the snapshot carries, which the shell passes as `briefId`: the pane used
    // to render forever "waiting for this project's baseline scan" because it was given no project.
    expect(await screen.findByTestId("pane-spec-studio")).toHaveTextContent(
      /Stage 2 · Proposal review/i,
    );
    expect(screen.getByLabelText(/^project$/i)).toHaveValue("project-1");
    expect(screen.getByLabelText(/^requirement$/i)).toHaveValue("brief-1");
  });

  test("a project with no frozen brief renders Stage 1 from its own baseline", async () => {
    const user = userEvent.setup();
    const hub = scriptedHub()
      .reply("GET", PROJECT_PATH, { project: projectResponse(), briefs: [] })
      .reply("GET", BRIEF_PATH, briefDetail());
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
    await waitFor(() => expect(store.getState().connection).toBe("live"));

    await user.click(screen.getByRole("button", { name: /spec studio/i }));

    // Stage 1 is scoped by the *project*, so it renders even with no brief: the baseline is what a
    // Commander drafts against.
    expect(await screen.findByTestId("pane-spec-studio")).toHaveTextContent(
      /Stage 1 · Requirement brief/i,
    );
    expect(screen.getByLabelText(/module topology/i)).toHaveTextContent("crates/panel-hub");
  });

  test("a Stage 3 blocked question reaches the inbox and binds the session to its ticket", async () => {
    const user = userEvent.setup();
    // The whole escalation path ends here: the Worker injected PANEL_TICKET_ID, the bridge stamped the
    // ask with it, the Hub found the running ticket and created this card
    // (`panel-hub::web_api::on_human_decision_requested`). The Hub's own inbox carries it too, so a
    // snapshot re-read (which every card frame triggers) agrees with the frame.
    const ask = attentionCard({
      card_id: "card-stage3",
      kind: "stage3_blocked_question",
      tier: "tier_2",
      ticket_id: "T1",
      title: "Ticket 1 is blocked on a decision",
      question: "Reuse the existing glob helper? (agent recommends `keep the helper`)",
      options: [
        { option_id: "keep the helper", label: "keep the helper", description: "answer" },
        { option_id: "write a second one", label: "write a second one", description: "answer" },
      ],
      answer_to: { session_id: "sess-T1", ask_id: "ask-1" },
    });
    const hub = scriptedHub().reply("GET", INBOX_PATH, {
      cards: [ask],
      batches: [],
      generated_at_ms: 10,
    });
    const { streams } = await renderApp(hub);
    streams.latest?.emit("attention_card_created", { type: "attention_card_created", data: { card: ask } });
    streams.latest?.emit("agent_telemetry", {
      type: "agent_telemetry",
      data: {
        heartbeat: {
          session_id: "sess-T1",
          managed: true,
          state: "awaiting_human",
          active_tool: null,
          reported_at_ms: 9_000,
        },
      },
    });

    // The landing pane is the inbox, so the card shows up without a click.
    const card = await screen.findByTestId("card-card-stage3");
    expect(card).toHaveTextContent(/Stage 3 · Blocked question/);
    expect(card).toHaveTextContent(/Unlocks 6 downstream tickets/);

    // …and the fleet binds that session to the ticket its open ask names.
    await user.click(screen.getByRole("button", { name: /fleet monitor/i }));
    expect(await screen.findByTestId("session-sess-T1")).toHaveTextContent(
      "Managed · Worktree T1",
    );
  });

  test("Stage 4 renders the bundle the Hub persisted for the requirement on screen", async () => {
    const user = userEvent.setup();
    const signOff = attentionCard({
      card_id: "card-signoff",
      kind: "stage4_sign_off",
      tier: "tier_2",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      question: "2 ticket(s) verified: 2 changed file(s), 1 public contract change(s).",
      options: [
        { option_id: "accept_and_merge", label: "Accept & Merge", description: "merge" },
        { option_id: "accept_and_tag", label: "Accept & Tag", description: "archive" },
      ],
    });
    const hub = scriptedHub()
      .reply("GET", INBOX_PATH, { cards: [signOff], batches: [], generated_at_ms: 10 })
      .reply("GET", BRIEF_PATH, briefDetail({ tickets: [ticketResponse({ ticket_id: "T1" })] }))
      .reply("GET", "/api/v1/briefs/brief-1/acceptance-bundle", {
        brief_id: "brief-1",
        bundle: acceptanceBundle(),
      });
    await renderApp(hub);

    await user.click(screen.getByRole("button", { name: /pipeline dag/i }));

    // AC2: the file table, the contract diff and the verify exit codes, read from the Hub.
    expect(await screen.findByTestId("bundle-files")).toHaveTextContent(
      "packages/panel-web/src/App.tsx",
    );
    expect(screen.getByTestId("bundle-contracts")).toHaveTextContent("signature_changed");
    expect(screen.getByTestId("verify-exit-global-0")).toHaveTextContent("2");
    expect(screen.getByRole("button", { name: /sign-off & merge/i })).toBeEnabled();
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
