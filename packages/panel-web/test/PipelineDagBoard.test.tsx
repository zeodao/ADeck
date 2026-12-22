/**
 * The Stage 3 / Stage 4 board seam: `docs/specs/m5-panel-web.md` ticket M5-T4's first two
 * acceptance criteria — the ticket DAG laid out by dependency layer with live `TicketStatus`
 * transitions (Phase A / Phase B, `retry_count`, `IntegrationMergeLock`), and the Stage 4
 * `AcceptanceBundle` review whose `Sign-off & Merge` lands the integration branch.
 *
 * The seam is the one §Testing Decisions §1 names: the view over the *real* `SseStore` and
 * `PanelClient`, driven through the deterministic Mock REST + SSE transport.
 */
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ReactElement } from "react";
import { useSyncExternalStore } from "react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import type { AttentionCard } from "../src/api/client";
import { PanelClient } from "../src/api/client";
import {
  CARD_OPTION_CANCEL_BRIEF,
  CARD_OPTION_STAGE3_COLD_RESUME,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
} from "../src/api/hub_rest";
import { SseStore } from "../src/api/sse_store";
import { computeConnectedChain } from "../src/components/dag";
import { computeDagLayout } from "../src/components/dag/dag_layout";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  PipelineDagBoard,
} from "../src/views/PipelineDagBoard";
import {
  acceptanceBundle,
  attentionCard,
  briefDetail,
  briefSummary,
  projectResponse,
  requirementBrief,
  ticketResponse,
} from "./support/fixtures";
import type { TicketResponse } from "../src/api/hub_rest";
import {
  FakeTimers,
  MockEventSourceFactory,
  MockHub,
  eventually,
} from "./support/mock_transport";

afterEach(cleanup);

// Canvas mode mounts React Flow, which needs these browser globals jsdom lacks, and the view-mode
// preference persists in localStorage between tests.
beforeEach(() => {
  localStorage.clear();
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
  if (typeof globalThis.DOMMatrixReadOnly === "undefined") {
    vi.stubGlobal(
      "DOMMatrixReadOnly",
      class {
        m22 = 1;
        constructor() {}
      },
    );
  }
});

afterEach(() => {
  vi.unstubAllGlobals();
  localStorage.clear();
});

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";
const SESSIONS_PATH = "/api/v1/sessions";

/** A Hub whose snapshot carries `tickets` for one brief, plus `cards` in the inbox. */
function scriptedHub(tickets: TicketResponse[], cards: AttentionCard[] = []): MockHub {
  return new MockHub()
    .reply("GET", INBOX_PATH, { cards, batches: [], generated_at_ms: 10 })
    .reply("GET", PROJECTS_PATH, [projectResponse()])
    .reply("GET", PROJECT_PATH, { project: projectResponse(), briefs: [briefSummary()] })
    .reply("GET", BRIEF_PATH, briefDetail({ tickets }));
}

/** A live store over `hub`, as the shell connects it. */
async function live(hub: MockHub): Promise<{
  hub: MockHub;
  store: SseStore;
  client: PanelClient;
  streams: MockEventSourceFactory;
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
  return { hub, store, client, streams };
}

/** The ticket ids a rendered layer holds, in DOM order. */
function layerTicketIds(depth: number): (string | null)[] {
  return within(screen.getByTestId(`dag-layer-${depth}`))
    .getAllByTestId(/^ticket-node-/)
    .map((node) => node.getAttribute("data-ticket-id"));
}

/** One ticket with the status a test is about. */
function ticket(
  ticketId: string,
  dependsOn: string[],
  status: TicketResponse["status"],
  overrides: Partial<TicketResponse> = {},
): TicketResponse {
  return ticketResponse({
    ticket_id: ticketId,
    status,
    depends_on: dependsOn,
    ...overrides,
  });
}

/** The Stage 4 sign-off card the Hub opens when the bundle arrives. */
function signOffCard(overrides: Partial<AttentionCard> = {}): AttentionCard {
  return attentionCard({
    card_id: "card-signoff",
    kind: "stage4_sign_off",
    tier: "tier_2",
    title: "Stage 4 sign-off: panel/brief-1/integration",
    question: "2 ticket(s) verified at c0ffee1: 2 changed file(s), 1 public contract change(s).",
    options: [
      { option_id: "accept_and_merge", label: "Accept & Merge", description: "merge locally" },
      { option_id: "accept_and_tag", label: "Accept & Tag", description: "archive as a tag" },
    ],
    ...overrides,
  });
}

/**
 * Render the board the way the shell does: `App.tsx` subscribes to the store, so a frame that lands
 * while the board is on screen re-renders it. The test plays that part.
 */
function renderBoard(
  store: SseStore,
  props: Partial<Omit<Parameters<typeof PipelineDagBoard>[0], "state">> = {},
): ReturnType<typeof render> {
  function LiveBoard(): ReactElement {
    const state = useSyncExternalStore(
      (onChange) => store.subscribe(onChange),
      () => store.getState(),
      () => store.getState(),
    );
    return <PipelineDagBoard state={state} briefId="brief-1" {...props} />;
  }
  return render(<LiveBoard />);
}

describe("PipelineDagBoard", () => {
  test("lays the frozen DAG out by topological dependency layer", async () => {
    // Diamond-ish: T0 and T3 unlock nothing else, T1 needs T0, T2 needs both.
    const { store } = await live(
      scriptedHub([
        ticket("T0", [], "succeeded"),
        ticket("T1", ["T0"], "ready"),
        ticket("T2", ["T0", "T1"], "pending"),
        ticket("T3", [], "running"),
      ]),
    );

    renderBoard(store);

    expect(layerTicketIds(0)).toEqual(["T0", "T3"]);
    expect(layerTicketIds(1)).toEqual(["T1"]);
    expect(layerTicketIds(2)).toEqual(["T2"]);
    // The layers are labelled by depth, so a reader can see the order the DAG unlocks in.
    expect(screen.getByTestId("dag-layer-0")).toHaveTextContent("Layer 0");
  });

  test("the board follows the requirement the shell selects when a project has two", async () => {
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", PROJECTS_PATH, [projectResponse()])
      .reply("GET", PROJECT_PATH, {
        project: projectResponse(),
        briefs: [
          briefSummary(),
          briefSummary({
            brief_id: "brief-2",
            requirement: requirementBrief({ brief_id: "brief-2", title: "Second requirement" }),
          }),
        ],
      })
      .reply("GET", BRIEF_PATH, briefDetail({ tickets: [ticketResponse({ ticket_id: "A1" })] }))
      .reply(
        "GET",
        "/api/v1/briefs/brief-2",
        briefDetail({
          brief: briefSummary({ brief_id: "brief-2" }),
          tickets: [ticketResponse({ ticket_id: "B1" })],
        }),
      );
    const { store } = await live(hub);

    // The shell's requirement picker (`App.tsx`) owns the choice; the board renders what it is given.
    const { rerender } = renderBoard(store);
    expect(layerTicketIds(0)).toEqual(["A1"]);

    rerender(<PipelineDagBoard state={store.getState()} briefId="brief-2" />);

    await waitFor(() => expect(layerTicketIds(0)).toEqual(["B1"]));
  });

  test("names each node's lifecycle state, including both verification phases", async () => {
    const { store } = await live(
      scriptedHub([
        ticket("T1", [], "pending"),
        ticket("T2", ["T1"], "ready"),
        ticket("T3", ["T2"], "running"),
        ticket("T4", ["T3"], "verifying_ticket"),
        ticket("T5", ["T4"], "merging_integration"),
        ticket("T6", ["T5"], "succeeded"),
        ticket("T7", ["T6"], "blocked"),
        ticket("T8", ["T7"], "failed"),
      ]),
    );

    renderBoard(store);

    const badge = (ticketId: string): string =>
      screen.getByTestId(`ticket-status-${ticketId}`).textContent ?? "";
    expect(badge("T1")).toBe("Pending");
    expect(badge("T2")).toBe("Ready");
    expect(badge("T3")).toBe("Running");
    expect(badge("T4")).toBe("VerifyingTicket (Phase A)");
    expect(badge("T5")).toBe("MergingIntegration (Phase B)");
    expect(badge("T6")).toBe("Succeeded");
    expect(badge("T7")).toBe("Blocked");
    expect(badge("T8")).toBe("Failed");
  });

  test("streams a ticket through Phase A → Phase B → Succeeded and moves the merge lock with it", async () => {
    const { store, streams } = await live(scriptedHub([ticket("T1", [], "running")]));
    renderBoard(store);
    expect(screen.getByTestId("ticket-status-T1")).toHaveTextContent("Running");
    expect(screen.getByTestId("merge-lock")).toHaveTextContent("free");

    const move = async (to: string): Promise<void> => {
      streams.latest?.emit("ticket_status_changed", {
        type: "ticket_status_changed",
        data: { brief_id: "brief-1", ticket_id: "T1", from: "previous", to },
      });
      await eventually(() =>
        expect(screen.getByTestId("ticket-status-T1").textContent).toBe(
          to === "verifying_ticket"
            ? "VerifyingTicket (Phase A)"
            : to === "merging_integration"
              ? "MergingIntegration (Phase B)"
              : "Succeeded",
        ),
      );
    };

    await move("verifying_ticket");
    // Phase A is ticket-local: nobody holds the integration lock yet.
    expect(screen.getByTestId("merge-lock")).toHaveTextContent("free");

    await move("merging_integration");
    expect(screen.getByTestId("merge-lock")).toHaveTextContent("held by T1");
    expect(screen.getByTestId("ticket-node-T1")).toHaveTextContent("IntegrationMergeLock");

    await move("succeeded");
    expect(screen.getByTestId("merge-lock")).toHaveTextContent("free");
  });

  test("shows the persisted auto-repair count against the ticket's own retry ceiling", async () => {
    // The count is the Hub's own persisted row field (`tickets.retry_count`), never a view guess.
    const { store } = await live(
      scriptedHub([ticket("T1", [], "verifying_ticket", { retry_count: 2 })]),
    );

    renderBoard(store);

    expect(screen.getByTestId("ticket-retries-T1")).toHaveTextContent("retry 2 / 3");
  });

  test("Stage 4 renders the sanitized bundle: file stats, contract diffs and every verify exit code", async () => {
    const { store, client } = await live(scriptedHub([ticket("T1", [], "succeeded")], [signOffCard()]));

    renderBoard(store, { client, bundle: acceptanceBundle() });

    const files = screen.getByTestId("bundle-files");
    const appRow = within(files).getByTestId("file-stat-packages/panel-web/src/App.tsx");
    expect(appRow).toHaveTextContent("packages/panel-web/src/App.tsx");
    expect(appRow).toHaveTextContent("+12");
    expect(appRow).toHaveTextContent("−3");

    const contracts = screen.getByTestId("bundle-contracts");
    const contract = within(contracts).getByTestId("contract-diff-0");
    expect(contract).toHaveTextContent("pub fn resolve_card");
    expect(contract).toHaveTextContent("signature_changed");
    expect(contract).toHaveTextContent("target_branch: Option<String>");

    const reports = screen.getByTestId("bundle-reports");
    expect(within(reports).getByTestId("verify-command-T1-0")).toHaveTextContent(
      "cargo clippy -p panel-web -- -D warnings",
    );
    expect(within(reports).getByTestId("verify-exit-T1-0")).toHaveTextContent("0");
    expect(within(reports).getByTestId("verify-command-global-0")).toHaveTextContent(
      "bash scripts/test-all.sh",
    );
    expect(within(reports).getByTestId("verify-exit-global-0")).toHaveTextContent("2");
  });

  test("Sign-off & Merge lands the integration branch through the sign-off card with default target_branch", async () => {
    const user = userEvent.setup();
    const resolvePath = "/api/v1/attention-inbox/card-signoff/resolve";
    const { hub, store, client } = await live(
      scriptedHub([ticket("T1", [], "succeeded")], [signOffCard()]).reply("POST", resolvePath, {
        card_id: "card-signoff",
        chosen_option_id: CARD_OPTION_ACCEPT_AND_MERGE,
        resolved_card_ids: ["card-signoff"],
        dispatched_ticket_ids: [],
      }),
    );

    renderBoard(store, { client, bundle: acceptanceBundle() });
    expect(screen.getByLabelText(/target branch/i)).toHaveValue("main");
    await user.click(screen.getByRole("button", { name: /sign-off & merge/i }));

    await waitFor(() => expect(hub.requestsTo("POST", resolvePath)).toHaveLength(1));
    expect(hub.requestsTo("POST", resolvePath)[0]?.body).toEqual({
      chosen_option_id: CARD_OPTION_ACCEPT_AND_MERGE,
      target_branch: "main",
    });
    expect(await screen.findByTestId("sign-off-note")).toHaveTextContent(/signed off/i);
  });

  test("Accept & Tag and editable target_branch are wired on Stage 4 sign-off", async () => {
    const user = userEvent.setup();
    const resolvePath = "/api/v1/attention-inbox/card-signoff/resolve";
    const { hub, store, client } = await live(
      scriptedHub([ticket("T1", [], "succeeded")], [signOffCard()]).reply("POST", resolvePath, {
        card_id: "card-signoff",
        chosen_option_id: CARD_OPTION_ACCEPT_AND_TAG,
        resolved_card_ids: ["card-signoff"],
        dispatched_ticket_ids: [],
      }),
    );

    renderBoard(store, { client, bundle: acceptanceBundle() });
    const branchInput = screen.getByLabelText(/target branch/i);
    await user.clear(branchInput);
    await user.type(branchInput, "release/v2");
    await user.click(screen.getByRole("button", { name: /accept & tag/i }));

    await waitFor(() => expect(hub.requestsTo("POST", resolvePath)).toHaveLength(1));
    expect(hub.requestsTo("POST", resolvePath)[0]?.body).toEqual({
      chosen_option_id: CARD_OPTION_ACCEPT_AND_TAG,
      target_branch: "release/v2",
    });
    expect(await screen.findByTestId("sign-off-note")).toHaveTextContent(/accepted & tagged/i);
  });

  test("Stage 4 conflict recovery card offering only accept_and_tag enables Accept & Tag", async () => {
    const recoveryCard = attentionCard({
      card_id: "card-stage4-recovery",
      kind: "degraded_recovery",
      tier: "tier_2",
      title: "Stage 4 merge conflict: panel/brief-1/integration",
      question: "Merge into main conflicted; archive as a tag instead.",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Accept & Tag", description: "archive" },
      ],
    });
    const { store, client } = await live(
      scriptedHub([ticket("T1", [], "succeeded")], [recoveryCard]),
    );

    renderBoard(store, { client, bundle: acceptanceBundle() });

    expect(screen.getByRole("button", { name: /sign-off & merge/i })).toBeDisabled();
    expect(screen.getByRole("button", { name: /accept & tag/i })).toBeEnabled();
  });

  test("VerifyReport wraps non-empty log_tail in an expandable <details><summary><pre> disclosure", async () => {
    const user = userEvent.setup();
    const { store, client } = await live(
      scriptedHub([ticket("T1", [], "succeeded")], [signOffCard()]),
    );

    renderBoard(store, { client, bundle: acceptanceBundle() });

    // Empty log_tail renders a dash with no disclosure toggle.
    expect(screen.queryByTestId("verify-log-T1-0")).toBeNull();
    expect(screen.getByTestId("verify-result-T1-0")).toHaveTextContent("—");

    // Non-empty log_tail renders an accessible expandable <details> element.
    const details = screen.getByTestId("verify-log-global-0") as HTMLDetailsElement;
    expect(details.tagName).toBe("DETAILS");
    expect(details.open).toBe(false);
    const summary = details.querySelector("summary");
    const pre = details.querySelector("pre");
    expect(summary).toHaveTextContent(/view log tail/i);
    expect(pre).toHaveTextContent("2 tests failed");

    await user.click(summary as HTMLElement);
    expect(details.open).toBe(true);
  });

  test("Stage 4 with no streamed bundle still shows what the sign-off card carries", async () => {
    const { store, client } = await live(scriptedHub([ticket("T1", [], "succeeded")], [signOffCard()]));

    renderBoard(store, { client });

    expect(screen.getByTestId("bundle-pending")).toHaveTextContent(/2 ticket\(s\) verified/);
    expect(screen.queryByTestId("bundle-files")).toBeNull();
    expect(screen.getByRole("button", { name: /sign-off & merge/i })).toBeTruthy();
  });

  test("a brief with no frozen DAG says so instead of rendering an empty board", async () => {
    const { store } = await live(scriptedHub([]));

    renderBoard(store);

    expect(screen.getByText(/no ticket dag has been frozen yet/i)).toBeTruthy();
  });

  test("renders SVG dependency edges and highlights transitive upstream/downstream chains on hover/focus", async () => {
    const t1 = ticket("T1", [], "succeeded");
    const t2 = ticket("T2", ["T1"], "running");
    const t3 = ticket("T3", ["T2"], "pending");
    const tOther = ticket("T4", [], "succeeded");
    const { store } = await live(scriptedHub([t1, t2, t3, tOther]));

    renderBoard(store);

    const svg = screen.getByTestId("dag-edges");
    expect(svg.querySelector('[data-edge="T1->T2"]')).toBeTruthy();
    expect(svg.querySelector('[data-edge="T2->T3"]')).toBeTruthy();

    fireEvent.mouseEnter(screen.getByTestId("ticket-node-T2"));

    expect(screen.getByTestId("ticket-node-T1")).toHaveAttribute("data-chain", "upstream");
    expect(screen.getByTestId("ticket-node-T2")).toHaveAttribute("data-chain", "focus");
    expect(screen.getByTestId("ticket-node-T3")).toHaveAttribute("data-chain", "downstream");
    expect(screen.getByTestId("ticket-node-T4").getAttribute("data-chain")).toBeNull();
    expect(svg.querySelector('[data-edge="T1->T2"]')).toHaveAttribute("data-highlighted", "true");
    expect(svg.querySelector('[data-edge="T2->T3"]')).toHaveAttribute("data-highlighted", "true");

    // Cycle-safe pure helper
    const cyclic = computeConnectedChain(
      [ticket("A", ["B"], "pending"), ticket("B", ["A"], "pending")],
      "A",
    );
    expect([...cyclic.activeIds].sort()).toEqual(["A", "B"]);
  });

  test("renders ImplementFlowLedgerSnapshot with live session controls (InjectFeedback & AbortSession)", async () => {
    const user = userEvent.setup();
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectResponse({ current_stage: "implement" })])
      .reply("GET", PROJECT_PATH, {
        project: projectResponse({ current_stage: "implement" }),
        briefs: [briefSummary({ stage: "implement" })],
      })
      .reply("GET", BRIEF_PATH, {
        ...briefDetail({ brief: briefSummary({ stage: "implement" }) }),
        implement_flow_ledger: {
          brief_id: "brief-1",
          integration_branch: "panel/brief-1/integration",
          state: "paused",
          final_review_status: "pending",
          active_summary: "Paused on T-1 reviewer check",
          notes_excerpt: "Need clarification on error code",
          tickets: [
            {
              ticket_id: "T-1",
              title: "Auth",
              wave: 1,
              status: "reviewing",
              reviewer_verdict: "needs_fixes",
              note: "Missing 401 test",
            },
          ],
          updated_at_ms: 500,
        },
      })
      .reply("GET", SESSIONS_PATH, {
        sessions: [
          {
            session_id: "sess-orch-1",
            worker_id: "worker-1",
            managed: true,
            state: "running",
            active_tool: "bash",
            cwd: "/repo",
            reported_at_ms: 500,
          },
        ],
      })
      .reply("POST", "/api/v1/sessions/sess-orch-1/feedback", {
        session_id: "sess-orch-1",
        worker_id: "worker-1",
        cmd_id: "cmd-fb-1",
      })
      .reply("POST", "/api/v1/sessions/sess-orch-1/abort", {
        session_id: "sess-orch-1",
        worker_id: "worker-1",
        cmd_id: "cmd-ab-1",
      });

    const { store, client } = await live(hub);
    renderBoard(store, { client, bundle: null });

    const ledger = screen.getByTestId("implement-flow-ledger");
    expect(within(ledger).getByTestId("implement-flow-state")).toHaveTextContent("paused");
    expect(within(ledger).getByTestId("implement-flow-final-review")).toHaveTextContent("pending");
    expect(within(ledger).getByTestId("implement-flow-active-summary")).toHaveTextContent(
      "Paused on T-1 reviewer check",
    );
    expect(within(ledger).getByTestId("implement-flow-notes")).toHaveTextContent(
      "Need clarification on error code",
    );
    expect(within(ledger).getByText("needs_fixes")).toBeInTheDocument();

    await user.type(
      within(ledger).getByLabelText("Feedback for sess-orch-1"),
      "Use 401 for expired cookies",
    );
    await user.click(within(ledger).getByRole("button", { name: "Inject Feedback" }));
    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/sessions/sess-orch-1/feedback")).toHaveLength(1),
    );
    expect(hub.requestsTo("POST", "/api/v1/sessions/sess-orch-1/feedback")[0]?.body).toEqual({
      message: "Use 401 for expired cookies",
    });

    await user.click(within(ledger).getByRole("button", { name: "Abort Session" }));
    await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Confirm abort" }));
    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/sessions/sess-orch-1/abort")).toHaveLength(1),
    );
  });

  test("Stage4Review exposes copyable git commands and Reject & Rework with feedback", async () => {
    const user = userEvent.setup();
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const signOff = attentionCard({
      card_id: "card-s4-rework",
      brief_id: "brief-1",
      kind: "stage4_sign_off",
      tier: "tier_2",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Accept & Merge", description: "merge" },
        { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Accept & Tag", description: "tag" },
        {
          option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK,
          label: "Reject & Rework",
          description: "rework",
        },
      ],
    });

    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [signOff], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectResponse({ current_stage: "accept" })])
      .reply("GET", PROJECT_PATH, {
        project: projectResponse({ current_stage: "accept" }),
        briefs: [briefSummary()],
      })
      .reply("GET", BRIEF_PATH, briefDetail())
      .reply("POST", `/api/v1/attention-inbox/${signOff.card_id}/resolve`, {
        card_id: signOff.card_id,
        chosen_option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK,
        resolved_card_ids: [signOff.card_id],
        dispatched_ticket_ids: [],
      });

    const { store, client } = await live(hub);
    renderBoard(store, { client, bundle: acceptanceBundle() });

    const gitBox = screen.getByTestId("stage4-git-commands");
    expect(gitBox).toHaveTextContent("git log --oneline main..panel/brief-1/integration");
    expect(gitBox).toHaveTextContent("git diff main..panel/brief-1/integration");

    await user.click(screen.getByTestId("copy-git-diff"));
    expect(writeText).toHaveBeenCalledWith("git diff main..panel/brief-1/integration");

    const reworkBtn = screen.getByTestId("stage4-rework-button");
    expect(reworkBtn).toBeDisabled();

    await user.type(
      screen.getByLabelText("Rework feedback for Stage 3"),
      "Fix the edge case in handler.rs",
    );
    expect(reworkBtn).toBeEnabled();
    await user.click(reworkBtn);

    await waitFor(() =>
      expect(hub.requestsTo("POST", `/api/v1/attention-inbox/${signOff.card_id}/resolve`)).toHaveLength(
        1,
      ),
    );
    expect(
      hub.requestsTo("POST", `/api/v1/attention-inbox/${signOff.card_id}/resolve`)[0]?.body,
    ).toEqual({
      chosen_option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK,
      target_branch: "main",
      note: "Fix the edge case in handler.rs",
    });
    expect(await screen.findByTestId("sign-off-note")).toHaveTextContent(/Stage 3/i);
  });

  test("defaults Stage 4 target branch to project.default_target_branch", async () => {
    const signOff = attentionCard({
      card_id: "card-s4-branch",
      brief_id: "brief-1",
      kind: "stage4_sign_off",
      tier: "tier_2",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Accept & Merge", description: "merge" },
      ],
    });
    const projectWithBranch = projectResponse({
      current_stage: "accept",
      default_target_branch: "develop",
    });
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [signOff], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectWithBranch])
      .reply("GET", PROJECT_PATH, { project: projectWithBranch, briefs: [briefSummary()] })
      .reply("GET", BRIEF_PATH, briefDetail());

    const { store, client } = await live(hub);
    renderBoard(store, { client, bundle: acceptanceBundle() });

    expect(screen.getByLabelText("Target branch")).toHaveValue("develop");
    const gitBox = screen.getByTestId("stage4-git-commands");
    expect(gitBox).toHaveTextContent("git log --oneline develop..panel/brief-1/integration");
  });

  test("renders Stage 3 recovery card and dispatches cold resume or cancel brief", async () => {
    const user = userEvent.setup();
    const recovery = attentionCard({
      card_id: "card-s3-rec",
      kind: "degraded_recovery",
      tier: "tier_1",
      title: "Stage 3 session lost",
      question: "Cold-resume Stage 3 or cancel?",
      options: [
        { option_id: CARD_OPTION_STAGE3_COLD_RESUME, label: "Cold Resume", description: "" },
        { option_id: CARD_OPTION_CANCEL_BRIEF, label: "Cancel Requirement", description: "" },
      ],
    });
    const projectImpl = projectResponse({ current_stage: "implement" });
    const briefImpl = briefSummary({ stage: "implement" });
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [recovery], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectImpl])
      .reply("GET", PROJECT_PATH, { project: projectImpl, briefs: [briefImpl] })
      .reply("GET", BRIEF_PATH, briefDetail({ brief: briefImpl }))
      .reply("POST", `/api/v1/attention-inbox/${recovery.card_id}/resolve`, {
        card_id: recovery.card_id,
        chosen_option_id: CARD_OPTION_STAGE3_COLD_RESUME,
        resolved_card_ids: [recovery.card_id],
        dispatched_ticket_ids: [],
      });

    const { store, client } = await live(hub);
    renderBoard(store, { client });

    expect(screen.getByTestId("stage3-recovery-card")).toBeInTheDocument();
    await user.click(screen.getByTestId("stage3-cold-resume-btn"));

    await waitFor(() =>
      expect(
        hub.requestsTo("POST", `/api/v1/attention-inbox/${recovery.card_id}/resolve`),
      ).toHaveLength(1),
    );
    expect(
      hub.requestsTo("POST", `/api/v1/attention-inbox/${recovery.card_id}/resolve`)[0]?.body,
    ).toEqual({
      chosen_option_id: CARD_OPTION_STAGE3_COLD_RESUME,
    });
  });

  test("the Stage 3 recovery red bar leaves when the Hub supersedes the card (ticket 04)", async () => {
    const recovery = attentionCard({
      card_id: "card-s3-rec",
      kind: "degraded_recovery",
      tier: "tier_1",
      title: "Stage 3 session lost",
      question: "Cold-resume Stage 3 or cancel?",
      options: [
        { option_id: CARD_OPTION_STAGE3_COLD_RESUME, label: "Cold Resume", description: "" },
        { option_id: CARD_OPTION_CANCEL_BRIEF, label: "Cancel Requirement", description: "" },
      ],
    });
    const projectImpl = projectResponse({ current_stage: "implement" });
    const briefImpl = briefSummary({ stage: "implement" });
    // The Hub stops returning a superseded card from the inbox projection, so the scripted
    // inbox goes empty once the frame lands.
    let superseded = false;
    const hub = new MockHub()
      .route("GET", INBOX_PATH, () => ({
        status: 200,
        body: { cards: superseded ? [] : [recovery], batches: [], generated_at_ms: 1 },
      }))
      .reply("GET", PROJECTS_PATH, [projectImpl])
      .reply("GET", PROJECT_PATH, { project: projectImpl, briefs: [briefImpl] })
      .reply("GET", BRIEF_PATH, briefDetail({ brief: briefImpl }));

    const { store, streams } = await live(hub);
    renderBoard(store);
    expect(screen.getByTestId("stage3-recovery-card")).toBeInTheDocument();

    // The Hub closes the stale card once the ledger seals / the brief enters Accept; the SSE
    // frame must retire it so the red bar leaves without any manual refresh.
    superseded = true;
    streams.latest?.emit("attention_card_superseded", {
      type: "attention_card_superseded",
      data: {
        card_id: recovery.card_id,
        brief_id: "brief-1",
        proposal_round: null,
        superseded_at_ms: 2,
      },
    });

    await eventually(() =>
      expect(screen.queryByTestId("stage3-recovery-card")).not.toBeInTheDocument(),
    );
  });

  test("Cancel Requirement in PipelineDagBoard posts /cancel and shows cancelled banner", async () => {
    const user = userEvent.setup();
    const projectImpl = projectResponse({ current_stage: "implement" });
    const briefImpl = briefSummary({ stage: "implement" });
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectImpl])
      .reply("GET", PROJECT_PATH, { project: projectImpl, briefs: [briefImpl] })
      .reply("GET", BRIEF_PATH, briefDetail({ brief: briefImpl }))
      .reply("POST", "/api/v1/briefs/brief-1/cancel", {
        brief_id: "brief-1",
        stage: "cancelled",
        closed_card_ids: [],
      });

    const { store, client } = await live(hub);
    renderBoard(store, { client });

    await user.click(screen.getByTestId("dag-cancel-brief-btn"));
    const dialog = screen.getByTestId("dag-cancel-brief-confirm");
    await user.click(within(dialog).getByRole("button", { name: "Confirm cancellation" }));

    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/briefs/brief-1/cancel")).toHaveLength(1),
    );
    expect(await screen.findByTestId("dag-brief-cancelled-banner")).toBeInTheDocument();
  });

  test("the real 5/1/1 DAG renders three swimlanes, seven nodes, and a finite canvas", async () => {
    const user = userEvent.setup();
    // The frozen DAG of the run this ticket diagnoses: five roots merge into t-02, then t-07.
    const roots = ["01", "03", "04", "05", "06"].map((id) =>
      ticket(`t-${id}`, [], "succeeded"),
    );
    const merge = ticket("t-02", roots.map((root) => root.ticket_id), "merging_integration");
    const tail = ticket("t-07", ["t-02"], "pending");
    const tickets = [...roots, merge, tail];
    const { store } = await live(scriptedHub(tickets));

    renderBoard(store);

    expect(layerTicketIds(0)).toHaveLength(5);
    expect(layerTicketIds(1)).toEqual(["t-02"]);
    expect(layerTicketIds(2)).toEqual(["t-07"]);
    for (const depth of [0, 1, 2]) {
      expect(screen.getByTestId(`dag-layer-${depth}`)).toBeInTheDocument();
    }
    expect(screen.getAllByTestId(/^ticket-node-/)).toHaveLength(7);

    // Canvas mode: the same seven nodes, at finite coordinates.
    await user.click(screen.getByRole("button", { name: "Canvas" }));
    await waitFor(() => expect(screen.getByTestId("ticket-node-t-02")).toBeInTheDocument());
    expect(screen.getAllByTestId(/^ticket-node-/)).toHaveLength(7);
    const layout = computeDagLayout(tickets);
    expect(layout.nodes).toHaveLength(7);
    for (const node of layout.nodes) {
      expect(Number.isFinite(node.x)).toBe(true);
      expect(Number.isFinite(node.y)).toBe(true);
    }
  });

  test("an unknown ticket status and a missing dependency degrade instead of crashing", async () => {
    // A newer Hub may report a status this console build does not know; it must render as a
    // neutral node, not tear the swimlanes down.
    const unknownStatus = "quantum" as unknown as TicketResponse["status"];
    const { store } = await live(
      scriptedHub([ticket("t-x", [], unknownStatus), ticket("t-y", ["t-missing"], "pending")]),
    );

    renderBoard(store);

    expect(screen.getByTestId("ticket-node-t-x")).toBeInTheDocument();
    expect(screen.getByTestId("ticket-status-t-x")).toBeInTheDocument();
    // A dependency that never froze still renders its dependent, in the first layer.
    expect(layerTicketIds(0)).toEqual(["t-x", "t-y"]);
  });

  test("renders coarse acceptance_gate banner for checking, recheck, and repairing phases", async () => {
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectResponse({ current_stage: "implement" })])
      .reply("GET", PROJECT_PATH, {
        project: projectResponse({ current_stage: "implement" }),
        briefs: [briefSummary({ stage: "implement" })],
      })
      .reply("GET", BRIEF_PATH, {
        ...briefDetail({ brief: briefSummary({ stage: "implement" }) }),
        implement_flow_ledger: {
          brief_id: "brief-1",
          state: "running",
          integration_branch: "panel/brief-1/integration",
          final_review_status: "ready",
          tickets: [],
          active_summary: "Global acceptance",
          notes_excerpt: "",
          acceptance_gate: {
            phase: "checking",
            repair_attempt: 0,
            max_repair_attempts: 2,
          },
          updated_at_ms: 1000,
        },
      });
    const { store, streams } = await live(hub);

    renderBoard(store);
    expect(screen.getByTestId("acceptance-gate-banner")).toHaveTextContent(
      "Running global acceptance checks…",
    );

    const sse = streams.latest!;
    act(() => {
      sse.emit("implement_flow_ledger_updated", {
        type: "implement_flow_ledger_updated",
        data: {
          project_id: "project-1",
          snapshot: {
            brief_id: "brief-1",
            state: "running",
            integration_branch: "panel/brief-1/integration",
            final_review_status: "ready",
            tickets: [],
            active_summary: "Auto-repair",
            notes_excerpt: "",
            acceptance_gate: {
              phase: "repairing",
              repair_attempt: 1,
              max_repair_attempts: 2,
            },
            updated_at_ms: 2000,
          },
        },
      });
    });
    expect(screen.getByTestId("acceptance-gate-banner")).toHaveTextContent(
      "Global acceptance failed; agent is running auto-repair 1/2…",
    );

    act(() => {
      sse.emit("implement_flow_ledger_updated", {
        type: "implement_flow_ledger_updated",
        data: {
          project_id: "project-1",
          snapshot: {
            brief_id: "brief-1",
            state: "running",
            integration_branch: "panel/brief-1/integration",
            final_review_status: "ready",
            tickets: [],
            active_summary: "Recheck",
            notes_excerpt: "",
            acceptance_gate: {
              phase: "checking",
              repair_attempt: 1,
              max_repair_attempts: 2,
            },
            updated_at_ms: 3000,
          },
        },
      });
    });
    expect(screen.getByTestId("acceptance-gate-banner")).toHaveTextContent(
      "Re-checking global acceptance (after repair 1/2)…",
    );
  });
});
