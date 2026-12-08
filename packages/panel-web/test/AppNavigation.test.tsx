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

import { App, NEW_BRIEF_SELECTION, targetPaneForCard } from "../src/App";
import { setLocale } from "../src/i18n";
import { setThemePreference } from "../src/lib/theme";
import { CSRF_HEADER, PanelClient } from "../src/api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_RETRY_MCP,
} from "../src/api/hub_rest";
import { SseStore } from "../src/api/sse_store";
import {
  acceptanceBundle,
  agentSession,
  attentionCard,
  briefDetail,
  briefSummary,
  projectResponse,
  requirementBrief,
  ticketResponse,
  wslMountWarning,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

afterEach(() => {
  localStorage.clear();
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
    .reply("GET", SESSIONS_PATH, { sessions: [] })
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
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Accept & Merge", description: "merge" },
        { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Accept & Tag", description: "archive" },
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

  test("selecting '+ New Brief' in RequirementPicker opens Stage 1 on an existing project and auto-selects Brief #2", async () => {
    const user = userEvent.setup();
    const brief2 = briefSummary({
      brief_id: "brief-2",
      project_id: "project-1",
      requirement: requirementBrief({ brief_id: "brief-2", title: "Second requirement" }),
      stage2_substate: "worker_exploring",
    });
    const hub = scriptedHub().reply("GET", "/api/v1/briefs/brief-2", briefDetail({ brief: brief2 }));
    const { streams } = await renderApp(hub);

    const briefSelect = screen.getByLabelText(/^requirement$/i);
    expect(briefSelect).toHaveValue("brief-1");

    // Pick "+ New Brief" from the landing Inbox pane: shell switches to Spec Studio in Stage 1 mode.
    await user.selectOptions(briefSelect, NEW_BRIEF_SELECTION);

    expect(await screen.findByTestId("pane-spec-studio")).toHaveTextContent(
      /Stage 1 · Requirement brief/i,
    );
    expect(briefSelect).toHaveValue(NEW_BRIEF_SELECTION);

    // When Brief #2 is created and streamed via `brief_created`, the picker auto-selects it.
    streams.latest?.emit("brief_created", { type: "brief_created", data: { brief: brief2 } });

    await waitFor(() => expect(briefSelect).toHaveValue("brief-2"));
    expect(await screen.findByTestId("pane-spec-studio")).toHaveTextContent(
      /Stage 2 · Proposal review/i,
    );
  });

  test("FleetMonitor receives live workerWarnings and wired Inject Feedback / Abort Session handlers", async () => {
    const user = userEvent.setup();
    const hub = scriptedHub()
      .reply("GET", SESSIONS_PATH, {
        sessions: [agentSession({ session_id: "sess-live-1", managed: true, state: "running" })],
      })
      .reply("POST", "/api/v1/sessions/sess-live-1/feedback", {
        session_id: "sess-live-1",
        worker_id: "worker-1",
        cmd_id: "cmd-fb-1",
      })
      .reply("POST", "/api/v1/sessions/sess-live-1/abort", {
        session_id: "sess-live-1",
        worker_id: "worker-1",
        cmd_id: "cmd-ab-1",
      });
    const { streams } = await renderApp(hub);

    streams.latest?.emit("worker_warning", {
      type: "worker_warning",
      data: { worker_id: "worker-1", warning: wslMountWarning({ repo_path: "/mnt/c/repo" }) },
    });

    await user.click(screen.getByRole("button", { name: /fleet monitor/i }));
    expect(await screen.findByTestId("wsl-warning")).toHaveTextContent("/mnt/c/repo");

    const row = await screen.findByTestId("session-sess-live-1");
    expect(row).toBeTruthy();

    await user.click(screen.getByRole("button", { name: /inject feedback/i }));
    await user.type(screen.getByLabelText(/feedback for sess-live-1/i), "run cargo test");
    await user.click(screen.getByRole("button", { name: /send feedback/i }));

    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/sessions/sess-live-1/feedback")).toHaveLength(1),
    );
    const [fbReq] = hub.requestsTo("POST", "/api/v1/sessions/sess-live-1/feedback");
    expect(fbReq?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
    expect(fbReq?.body).toEqual({ message: "run cargo test" });

    await user.click(screen.getByRole("button", { name: /abort session/i }));
    await user.click(screen.getByRole("button", { name: /confirm abort/i }));
    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/sessions/sess-live-1/abort")).toHaveLength(1),
    );
    const [abReq] = hub.requestsTo("POST", "/api/v1/sessions/sess-live-1/abort");
    expect(abReq?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
  });

  test("clicking Inspect on an Attention Inbox card jumps to its scoped project, brief, and pane", async () => {
    const user = userEvent.setup();
    const project2 = projectResponse({ project_id: "project-2", name: "Beta" });
    const brief2 = briefSummary({
      brief_id: "brief-2",
      project_id: "project-2",
      requirement: requirementBrief({
        brief_id: "brief-2",
        project_id: "project-2",
        title: "Beta Feature",
      }),
    });
    const stage3Card = attentionCard({
      card_id: "card-jump-beta",
      project_id: "project-2",
      brief_id: "brief-2",
      ticket_id: "T9",
      kind: "stage3_blocked_question",
      title: "Beta T9 blocked",
    });
    const hub = scriptedHub()
      .reply("GET", INBOX_PATH, { cards: [stage3Card], batches: [], generated_at_ms: 10 })
      .reply("GET", PROJECTS_PATH, [projectResponse(), project2])
      .reply("GET", "/api/v1/projects/project-2", { project: project2, briefs: [brief2] })
      .reply(
        "GET",
        "/api/v1/briefs/brief-2",
        briefDetail({ brief: brief2, tickets: [ticketResponse({ ticket_id: "T9" })] }),
      );
    await renderApp(hub);

    await user.click(await screen.findByTestId("inspect-card-card-jump-beta"));

    expect(await screen.findByTestId("pane-pipeline-dag")).toBeTruthy();
    expect(screen.getByLabelText(/^project$/i)).toHaveValue("project-2");
    expect(screen.getByLabelText(/^requirement$/i)).toHaveValue("brief-2");
    expect(screen.getByTestId("ticket-node-T9")).toBeTruthy();
  });

  test("empty-project Spec Studio lets an operator register a project directly in the console", async () => {
    const user = userEvent.setup();
    const createdProject = projectResponse({
      project_id: "proj-created",
      name: "Fresh Repo",
      worker_id: "worker-1",
      baseline_facts: null,
      baseline_commit_sha: null,
    });
    const hub = scriptedHub()
      .reply("GET", PROJECTS_PATH, [])
      .reply("GET", TOKENS_PATH, {
        workers: [
          {
            worker_id: "worker-1",
            name: "work-wsl-01",
            last_seen_at_ms: 9_000,
            last_ack_seq_id: 1,
            status: "active",
            revoked_at_ms: null,
          },
        ],
      })
      .reply("POST", PROJECTS_PATH, createdProject, 201);
    await renderApp(hub);

    await user.click(screen.getByRole("button", { name: /spec studio/i }));
    const emptySection = await screen.findByTestId("no-project");
    expect(emptySection).toBeTruthy();

    await user.type(screen.getByLabelText(/project name/i), "Fresh Repo");
    await user.selectOptions(screen.getByLabelText(/assigned worker/i), "worker-1");
    await user.click(screen.getByRole("button", { name: /register project/i }));

    await waitFor(() => expect(hub.requestsTo("POST", PROJECTS_PATH)).toHaveLength(1));
    expect(hub.requestsTo("POST", PROJECTS_PATH)[0]?.body).toEqual({
      name: "Fresh Repo",
      worker_id: "worker-1",
    });
    // The new project is immediately selected in the shell and opens Stage 1.
    expect(await screen.findByLabelText(/^project$/i)).toHaveValue("proj-created");
    expect(await screen.findByText(/Stage 1 · Requirement brief/i)).toBeTruthy();
  });

  test("targetPaneForCard routes Stage 2, Stage 3, and Stage 4 (including conflict recovery) cards", () => {
    expect(targetPaneForCard(attentionCard({ kind: "stage2_spec_gate" }))).toBe("spec-studio");
    expect(
      targetPaneForCard(
        attentionCard({
          kind: "degraded_recovery",
          options: [{ option_id: CARD_OPTION_RETRY_MCP, label: "Retry MCP", description: "retry" }],
        }),
      ),
    ).toBe("spec-studio");
    expect(
      targetPaneForCard(
        attentionCard({
          kind: "degraded_recovery",
          options: [
            { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Accept & Tag", description: "tag" },
          ],
        }),
      ),
    ).toBe("pipeline-dag");
    expect(targetPaneForCard(attentionCard({ kind: "stage3_blocked_question" }))).toBe(
      "pipeline-dag",
    );
    expect(targetPaneForCard(attentionCard({ kind: "pre_flight_dirty_tree" }))).toBe("spec-studio");
    expect(targetPaneForCard(attentionCard({ kind: "stage4_sign_off" }))).toBe("pipeline-dag");
  });

  test("sidebar renders live Attention Inbox / Fleet Monitor badges, Tier 2 indicator, and persists collapse", async () => {
    const user = userEvent.setup();
    const hub = scriptedHub()
      .reply("GET", INBOX_PATH, {
        cards: [
          attentionCard({ card_id: "c1", tier: "tier_1" }),
          attentionCard({ card_id: "c2", tier: "tier_2", kind: "stage3_blocked_question" }),
        ],
        batches: [],
        generated_at_ms: 10,
      })
      .reply("GET", SESSIONS_PATH, {
        sessions: [agentSession({ session_id: "s1", managed: true })],
      });
    await renderApp(hub);

    expect(screen.getByTestId("nav-badge-inbox")).toHaveTextContent("2");
    expect(screen.getByTestId("inbox-tier2-dot")).toBeTruthy();
    expect(screen.getByTestId("nav-badge-fleet")).toHaveTextContent("1");

    const sidebar = screen.getByTestId("workbench-sidebar");
    expect(sidebar).toHaveAttribute("data-collapsed", "false");
    await user.click(screen.getByTestId("sidebar-collapse-toggle"));
    expect(sidebar).toHaveAttribute("data-collapsed", "true");
    expect(localStorage.getItem("panel-sidebar-collapsed")).toBe("true");
  });

  test("shell footer switches theme and locale live", async () => {
    const user = userEvent.setup();
    await renderApp();

    const sidebar = screen.getByTestId("workbench-sidebar");
    const lightBtn = Array.from(sidebar.querySelectorAll("button")).find(
      (btn) => btn.textContent === "Light",
    );
    expect(lightBtn).toBeTruthy();
    await user.click(lightBtn as HTMLButtonElement);
    expect(
      document.head.querySelector<HTMLMetaElement>('meta[name="color-scheme"]')?.content,
    ).toBe("light");

    const zhBtn = Array.from(sidebar.querySelectorAll("button")).find(
      (btn) => btn.textContent === "中文",
    );
    expect(zhBtn).toBeTruthy();
    await user.click(zhBtn as HTMLButtonElement);
    expect(document.documentElement.lang).toBe("zh-CN");
    expect(screen.getByRole("button", { name: /决策收件箱/i })).toBeTruthy();
  });
});
