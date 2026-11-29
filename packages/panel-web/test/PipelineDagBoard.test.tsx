/**
 * The Stage 3 / Stage 4 board seam: `docs/specs/m5-panel-web.md` ticket M5-T4's first two
 * acceptance criteria — the ticket DAG laid out by dependency layer with live `TicketStatus`
 * transitions (Phase A / Phase B, `retry_count`, `IntegrationMergeLock`), and the Stage 4
 * `AcceptanceBundle` review whose `Sign-off & Merge` lands the integration branch.
 *
 * The seam is the one §Testing Decisions §1 names: the view over the *real* `SseStore` and
 * `PanelClient`, driven through the deterministic Mock REST + SSE transport.
 */
import { cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ReactElement } from "react";
import { useSyncExternalStore } from "react";
import { afterEach, describe, expect, test } from "vitest";

import type { AcceptanceBundle, AttentionCard } from "../src/api/client";
import { PanelClient } from "../src/api/client";
import { SseStore } from "../src/api/sse_store";
import { PipelineDagBoard } from "../src/views/PipelineDagBoard";
import {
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

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";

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
function ticket(ticketId: string, dependsOn: string[], status: TicketResponse["status"]): TicketResponse {
  return ticketResponse({
    ticket_id: ticketId,
    status,
    depends_on: dependsOn,
  });
}

/** The sanitized Stage 4 bundle, as `panel-worker`'s `verify_loop` builds one. */
function acceptanceBundle(overrides: Partial<AcceptanceBundle> = {}): AcceptanceBundle {
  return {
    brief_id: "brief-1",
    project_id: "project-1",
    integration_branch: "panel/brief-1/integration",
    head_commit_sha: "c0ffee1",
    generated_at_ms: 9_000,
    file_diffs: [
      { path: "packages/panel-web/src/App.tsx", additions: 12, deletions: 3 },
      { path: "packages/panel-web/src/views/PipelineDagBoard.tsx", additions: 240, deletions: 0 },
    ],
    contract_diffs: [
      {
        path: "packages/panel-web/src/api/client.ts",
        item_path: "pub fn resolve_card",
        change: "signature_changed",
        before_signature: "fn resolve_card(card_id: &str)",
        after_signature: "fn resolve_card(card_id: &str, target_branch: Option<String>)",
      },
    ],
    ticket_reports: [
      {
        ticket_id: "T1",
        phase: "phase_a",
        passed: true,
        ran_at_ms: 8_000,
        results: [
          { command: "cargo clippy -p panel-web -- -D warnings", exit_code: 0, duration_ms: 1_200, log_tail: "" },
        ],
      },
    ],
    global_verify_report: {
      ticket_id: null,
      phase: "global_acceptance",
      passed: false,
      ran_at_ms: 8_500,
      results: [
        { command: "bash scripts/test-all.sh", exit_code: 2, duration_ms: 42_000, log_tail: "2 tests failed" },
      ],
    },
    ...overrides,
  };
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
    return <PipelineDagBoard state={state} {...props} />;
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

  test("the board follows the requirement the Commander picks when a project has two", async () => {
    const user = userEvent.setup();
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

    renderBoard(store);
    expect(layerTicketIds(0)).toEqual(["A1"]);

    await user.selectOptions(screen.getByLabelText(/requirement/i), "brief-2");

    await eventually(() => expect(layerTicketIds(0)).toEqual(["B1"]));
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

  test("shows the auto-repair count against the ticket's own retry ceiling", async () => {
    const { store } = await live(scriptedHub([ticket("T1", [], "verifying_ticket")]));

    renderBoard(store, { retryCounts: { T1: 2 } });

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

  test("Sign-off & Merge lands the integration branch through the sign-off card", async () => {
    const user = userEvent.setup();
    const resolvePath = "/api/v1/attention-inbox/card-signoff/resolve";
    const { hub, store, client } = await live(
      scriptedHub([ticket("T1", [], "succeeded")], [signOffCard()]).reply("POST", resolvePath, {
        card_id: "card-signoff",
        chosen_option_id: "accept_and_merge",
        resolved_card_ids: ["card-signoff"],
        dispatched_ticket_ids: [],
      }),
    );

    renderBoard(store, { client, bundle: acceptanceBundle() });
    await user.click(screen.getByRole("button", { name: /sign-off & merge/i }));

    await waitFor(() => expect(hub.requestsTo("POST", resolvePath)).toHaveLength(1));
    expect(hub.requestsTo("POST", resolvePath)[0]?.body).toEqual({
      chosen_option_id: "accept_and_merge",
    });
    expect(await screen.findByTestId("sign-off-note")).toHaveTextContent(/signed off/i);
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
});
