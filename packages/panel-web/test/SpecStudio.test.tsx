/**
 * The Spec Studio seam: `docs/specs/m5-panel-web.md` ticket M5-T3's acceptance criteria, driven the
 * way a Commander drives them — pick modules, freeze a brief, read the conclusion-first report,
 * answer the open questions, adjust the ticket graph, and decide.
 *
 * The harness is the highest-level seam the module spec names: the real `SpecStudio` over the real
 * `SseStore` and `PanelClient`, with a deterministic Mock REST + SSE transport behind them
 * (`docs/specs/m5-panel-web.md` §Testing Decisions §1). Assertions therefore cover both the DOM and
 * the requests `panel-hub` actually received.
 */
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { CSRF_HEADER, PanelClient } from "../src/api/client";
import type { AttentionCard, ComparisonReport, Stage2SubState } from "../src/api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
  CARD_OPTION_REFINE_MCP_SOLUTION,
  CARD_OPTION_REJECT_AND_RE_EXPLORE,
  CARD_OPTION_RETRY_MCP,
  CARD_OPTION_RETRY_STAGE2_SESSION,
  type CreateBriefRequest,
  type ResolveCardRequest,
} from "../src/api/hub_rest";
import { SseStore } from "../src/api/sse_store";
import {
  CARD_OPTION_RETRY_STAGE2_SESSION as STUDIO_RETRY_STAGE2_SESSION,
  SpecStudio,
  realityCheckCounts,
  validateTicketDag,
} from "../src/views/SpecStudio";
import {
  attentionCard,
  briefSummary,
  comparisonReport,
  openQuestion,
  projectResponse,
  repoBaselineFacts,
  realityCheck,
  requirementBrief,
  roundResponse,
  ticketDagDraft,
  ticketDraftItem,
} from "./support/fixtures";
import { MockEventSourceFactory, MockHub } from "./support/mock_transport";

afterEach(cleanup);

const NOW = 1_700_000_100_000;
const CSRF_TOKEN = "csrf-1";
const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";
const BRIEFS_PATH = "/api/v1/projects/project-1/briefs";
const GATE_CARD = "card-gate";
const RECOVERY_CARD = "card-recovery";

/** The project whose baseline the Stage 1 draft is scoped from: two modules, so one can be picked. */
const PROJECT = projectResponse({
  baseline_facts: repoBaselineFacts({
    module_topology: [
      { depends_on: [], path: "crates/panel-hub", summary: "the Hub" },
      { depends_on: ["crates/panel-hub"], path: "packages/panel-web", summary: "the console" },
    ],
  }),
});

/** The Stage 2 spec gate card, carrying the three options the Hub routes. */
function gateCard(overrides: Partial<AttentionCard> = {}): AttentionCard {
  return attentionCard({
    card_id: GATE_CARD,
    kind: "stage2_spec_gate",
    tier: "tier_2",
    title: "Stage 2 spec gate: the console",
    question: "Approve, re-explore or refine?",
    options: [
      { option_id: "approve_and_freeze", label: "Approve & Freeze Spec", description: "" },
      { option_id: "reject_and_re_explore", label: "Reject & Re-Explore", description: "" },
      { option_id: "refine_mcp_solution", label: "Refine MCP Solution", description: "" },
    ],
    ...overrides,
  });
}

/** The `FailedDegraded` recovery card: retry the external call, or go single-proposal. */
function recoveryCard(overrides: Partial<AttentionCard> = {}): AttentionCard {
  return attentionCard({
    card_id: RECOVERY_CARD,
    kind: "degraded_recovery",
    tier: "tier_1",
    title: "solution-mcp degraded on round 1",
    question: "Retry it, or degrade to a single-proposal DAG?",
    options: [
      { option_id: "retry_mcp", label: "Retry MCP", description: "" },
      { option_id: "degrade_to_single_proposal", label: "Degrade", description: "" },
    ],
    ...overrides,
  });
}

/** What the Hub answers once a decision is recorded. */
function resolveReply(cardId: string, chosenOptionId: string): unknown {
  return {
    card_id: cardId,
    chosen_option_id: chosenOptionId,
    resolved_card_ids: [cardId],
    dispatched_ticket_ids: [],
  };
}

/** The dispatch an accepted brief queues for the Worker. */
const DISPATCH = {
  cmd_id: "cmd-1",
  command: {
    type: "dispatch_explore",
    data: { brief: requirementBrief(), head_commit_sha: "958c7b4", proposal_round: 1 },
  },
  issued_at_ms: NOW,
  seq_id: 1,
  worker_id: "worker-1",
};

/** What a test varies about the brief under review. */
interface StudioOptions {
  /** The open cards the inbox (and the brief detail) carry. */
  cards?: AttentionCard[];
  /** The Stage 2 report; `null` for a round that has not produced one. */
  report?: ComparisonReport | null;
  substate?: Stage2SubState;
  activeRound?: number;
  roundOverride?: Partial<ReturnType<typeof roundResponse>>;
}

/** A Hub scripted with one project, one brief and the Stage 2 decision routes. */
function studioHub(options: StudioOptions = {}): MockHub {
  const substate = options.substate ?? "wait_decision";
  const activeRound = options.activeRound ?? 1;
  const report = options.report === undefined ? comparisonReport() : options.report;
  const cards = options.cards ?? [gateCard()];
  const brief = briefSummary({ stage2_substate: substate, active_round: activeRound });
  return new MockHub()
    .reply("GET", INBOX_PATH, { cards, batches: [], generated_at_ms: NOW })
    .reply("GET", PROJECTS_PATH, [PROJECT])
    .reply("GET", PROJECT_PATH, { project: PROJECT, briefs: [brief] })
    .reply("GET", BRIEF_PATH, {
      brief,
      round: {
        ...roundResponse({ round: activeRound, comparison_report: report }),
        ...options.roundOverride,
      },
      tickets: [],
      open_cards: cards,
    })
    .reply(
      "POST",
      `${INBOX_PATH}/${GATE_CARD}/resolve`,
      resolveReply(GATE_CARD, "approve_and_freeze"),
    )
    .reply(
      "POST",
      `${INBOX_PATH}/${RECOVERY_CARD}/resolve`,
      resolveReply(RECOVERY_CARD, "retry_mcp"),
    )
    .reply(
      "POST",
      BRIEFS_PATH,
      {
        brief: briefSummary({
          brief_id: "brief-new",
          stage2_substate: "worker_exploring",
          active_round: 1,
        }),
        command: DISPATCH,
      },
      201,
    );
}

/** Mount the studio over a connected store; `briefId: null` renders Stage 1. */
async function mountStudio(
  options: StudioOptions & { briefId?: string | null } = {},
): Promise<{ hub: MockHub; store: SseStore; sources: MockEventSourceFactory }> {
  const hub = studioHub(options);
  const client = new PanelClient({ fetch: hub.fetch });
  client.setCsrfToken(CSRF_TOKEN);
  const sources = new MockEventSourceFactory();
  const store = new SseStore({ client, createEventSource: sources.create });
  await store.connect();
  render(
    <SpecStudio
      client={client}
      store={store}
      projectId="project-1"
      briefId={options.briefId === undefined ? "brief-1" : options.briefId}
      now={() => NOW}
    />,
  );
  return { hub, store, sources };
}

describe("SpecStudio", () => {
  describe("Stage 1", () => {
    test("renders the baseline facts and freezes a RequirementBrief into Stage 2", async () => {
      const user = userEvent.setup();
      const { hub } = await mountStudio({ briefId: null });

      // The pre-synced `RepoBaselineFacts`, as the Worker scanned them.
      expect(screen.getByText("crates/panel-hub")).toBeTruthy();
      expect(screen.getByText("packages/panel-web")).toBeTruthy();
      expect(screen.getByText(/the console/)).toBeTruthy();
      expect(screen.getByText("typescript")).toBeTruthy();
      expect(screen.getByText("bash scripts/test-all.sh")).toBeTruthy();

      await user.click(screen.getByRole("checkbox", { name: /packages\/panel-web/ }));
      await user.click(screen.getByLabelText(/fast-track/i));
      await user.type(screen.getByLabelText(/^title$/i), "Console Stage 2 review");
      await user.type(screen.getByLabelText(/^goal$/i), "review both proposals without reading both");
      await user.click(screen.getByRole("button", { name: /freeze brief/i }));

      await waitFor(() => expect(hub.requestsTo("POST", BRIEFS_PATH)).toHaveLength(1));
      const posted = hub.requestsTo("POST", BRIEFS_PATH)[0]?.body as CreateBriefRequest;
      expect(posted.head_commit_sha).toBe("958c7b4");
      expect(posted.brief).toMatchObject({
        project_id: "project-1",
        title: "Console Stage 2 review",
        goal: "review both proposals without reading both",
        target_modules: ["packages/panel-web"],
        fast_track: true,
        created_at_ms: NOW,
      });
      expect(posted.brief.brief_id).toMatch(/^brief_/);
      expect(hub.requestsTo("POST", BRIEFS_PATH)[0]?.headers[CSRF_HEADER.toLowerCase()]).toBe(
        CSRF_TOKEN,
      );

      // Freezing starts Stage 2: the view switches to the round the new brief is exploring.
      expect(await screen.findByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
      expect(screen.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
        "data-step-state",
        "running",
      );
    });

    test("Stage 1 Fast-Track help text omits raw internal doc pointers", async () => {
      await mountStudio({ briefId: null });

      const studioText = document.body.textContent ?? "";
      expect(studioText).not.toContain("GLOSSARY.md");
      expect(studioText).not.toContain("§3");
    });
  });

  describe("Stage 1 guards", () => {
    test("a brief the snapshot does not hold is a loading state, not a fresh draft", async () => {
      // Freezing from here would mint a second brief for a requirement that already has one, so the
      // named-but-unknown brief renders no form at all.
      await mountStudio({ briefId: "brief-unknown" });

      expect(screen.getByTestId("brief-pending")).toHaveTextContent(/brief-unknown/);
      expect(screen.queryByRole("button", { name: /freeze brief/i })).toBeNull();
      expect(screen.queryByLabelText(/^title$/i)).toBeNull();
    });

    test("a project the Hub has not scanned yet waits instead of rendering an empty form", async () => {
      // The baseline the Stage 1 form reads is `state.projectsById`, i.e. the projects list.
      const hub = studioHub().reply("GET", PROJECTS_PATH, [
        { ...PROJECT, baseline_facts: null, baseline_commit_sha: null },
      ]);
      const client = new PanelClient({ fetch: hub.fetch });
      const store = new SseStore({ client, createEventSource: new MockEventSourceFactory().create });
      await store.connect();
      render(
        <SpecStudio client={client} store={store} projectId="project-1" briefId={null} now={() => NOW} />,
      );

      expect(screen.getByText(/waiting for this project's baseline scan/i)).toBeTruthy();
      expect(screen.queryByRole("button", { name: /freeze brief/i })).toBeNull();
    });
  });

  describe("Stage 2 · conclusion-first review", () => {
    test("renders the reality-check bar, the synthesized proposal and the evidence-backed rejections", async () => {
      await mountStudio();

      expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
      expect(screen.getByTestId("stage2-step-wait_decision")).toHaveAttribute(
        "data-step-state",
        "waiting_human",
      );
      expect(screen.getByTestId("stat-verified")).toHaveTextContent("Verified 1");
      expect(screen.getByTestId("stat-conflict")).toHaveTextContent("Conflict 1");
      expect(screen.getByTestId("stat-infeasible")).toHaveTextContent("Infeasible 1");
      expect(screen.getByTestId("stat-adopted")).toHaveTextContent("Adopted from MCP 1");
      expect(screen.getByTestId("stat-open-questions")).toHaveTextContent("Open questions 2");

      // The synthesized proposal summary is visible.
      expect(
        within(screen.getByTestId("synthesized-summary-panel")).getAllByText(
          /the console needs a conclusion-first Stage 2 review screen/,
        )[0],
      ).toBeTruthy();
      expect(screen.getByText("render the reality checks as one stat bar")).toBeTruthy();
      expect(screen.getByText(/cheapest first read/)).toBeTruthy();

      // A rejected idea carries its <REPO_ROOT> evidence and never the code behind it.
      expect(screen.getByText("the Hub owns exactly one resolve route")).toBeTruthy();
      expect(
        screen.getByText("<REPO_ROOT>/crates/panel-hub/src/web_api.rs:1899"),
      ).toBeTruthy();

      // Both open questions are decision selectors.
      const owner = screen.getByRole("group", { name: /Which proposal owns the DAG/ });
      expect(within(owner).getByRole("radio", { name: "own proposal" })).toBeTruthy();
      expect(within(owner).getByRole("radio", { name: "external proposal" })).toBeTruthy();
      expect(
        screen.getByRole("group", { name: /Where do the raw proposals live/ }),
      ).toBeTruthy();

      // The ticket DAG is on screen and adjustable.
      expect(screen.getByLabelText("T1 verify_cmds")).toHaveValue(
        "pnpm --filter panel-web test SpecStudio",
      );
      expect(screen.getByLabelText("T2 owned_paths")).toHaveValue(
        "packages/panel-web/src/App.tsx",
      );
    });

    test("keeps both raw proposals in a disclosure that is closed until asked for", async () => {
      const user = userEvent.setup();
      await mountStudio();

      const disclosure = screen.getByTestId("raw-proposals-disclosure") as HTMLDetailsElement;
      expect(disclosure.open).toBe(false);

      const summary = disclosure.querySelector("summary");
      expect(summary).toBeTruthy();
      if (summary) await user.click(summary);
      expect(disclosure.open).toBe(true);

      const drawer = screen.getByRole("region", { name: /raw proposals/i });
      expect(within(drawer).getByText(/Worker: one screen with tabs/)).toBeTruthy();
      expect(within(drawer).getByText(/MCP: split review from authoring/)).toBeTruthy();
      expect(within(drawer).getByText(/names the round boundary explicitly/)).toBeTruthy();

      if (summary) await user.click(summary);
      expect(disclosure.open).toBe(false);
    });
  });

  describe("Stage 2 · freezing the spec", () => {
    test("Approve & Freeze Spec stays disabled until every open question is answered", async () => {
      const user = userEvent.setup();
      await mountStudio();

      const approve = screen.getByRole("button", { name: /approve & freeze spec/i });
      expect(approve).toBeDisabled();
      expect(screen.getByTestId("approve-gate")).toHaveTextContent(
        "Answer 2 open questions to freeze the spec.",
      );

      await user.click(answerRadio(/Which proposal owns the DAG/, "own proposal"));

      expect(approve).toBeDisabled();
      expect(screen.getByTestId("approve-gate")).toHaveTextContent(
        "Answer 1 open question to freeze the spec.",
      );

      await user.click(answerRadio(/Where do the raw proposals live/, "drawer"));

      expect(approve).toBeEnabled();
      expect(screen.queryByTestId("approve-gate")).toBeNull();
    });

    test("an edited TicketDAGDraft and the answers travel in the approval payload", async () => {
      const user = userEvent.setup();
      const { hub } = await mountStudio();

      await user.click(answerRadio(/Which proposal owns the DAG/, "own proposal"));
      await user.click(answerRadio(/Where do the raw proposals live/, "drawer"));

      // Micro-edit T1 before freezing: one more verify command and one more owned path.
      const verifyCmds = screen.getByLabelText("T1 verify_cmds");
      await user.clear(verifyCmds);
      await user.type(
        verifyCmds,
        "pnpm --filter panel-web test SpecStudio{enter}cargo test --all-targets",
      );
      const ownedPaths = screen.getByLabelText("T1 owned_paths");
      await user.type(ownedPaths, "{enter}packages/panel-web/src/api/**");

      await user.click(screen.getByRole("button", { name: /approve & freeze spec/i }));

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
      );
      const request = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0];
      const body = request?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe("approve_and_freeze");
      expect(body.open_question_answers).toEqual([
        { question_id: "q-owner", answer: "own proposal" },
        { question_id: "q-drawer", answer: "drawer" },
      ]);
      const t1 = body.ticket_dag?.tickets.find((ticket) => ticket.ticket_id === "T1");
      expect(t1?.verify_cmds).toEqual([
        "pnpm --filter panel-web test SpecStudio",
        "cargo test --all-targets",
      ]);
      expect(t1?.owned_paths).toEqual([
        "packages/panel-web/src/views/SpecStudio.tsx",
        "packages/panel-web/src/api/**",
      ]);
      expect(body.ticket_dag?.brief_id).toBe("brief-1");
      expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe(CSRF_TOKEN);

      // The Hub accepted the freeze: the screen says so without waiting for a reload.
      await waitFor(() => {
        expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
        expect(screen.getByTestId("stage2-step-spec_frozen")).toHaveAttribute(
          "data-step-state",
          "done",
        );
      });
    });

    test("a DAG edit that leaves a ticket unverifiable blocks the freeze", async () => {
      const user = userEvent.setup();
      await mountStudio();
      await user.click(answerRadio(/Which proposal owns the DAG/, "own proposal"));
      await user.click(answerRadio(/Where do the raw proposals live/, "drawer"));

      await user.clear(screen.getByLabelText("T2 verify_cmds"));

      expect(screen.getByRole("button", { name: /approve & freeze spec/i })).toBeDisabled();
      expect(screen.getByTestId("approve-gate")).toHaveTextContent(
        "T2: verify_cmds must not be empty.",
      );
    });

    test("gates Approve & Freeze Spec only on mandatory open_questions while submitting chosen optional answers", async () => {
      const user = userEvent.setup();
      const mixedReport = comparisonReport({
        open_questions: [
          openQuestion({
            question_id: "q-req",
            question: "Required storage engine?",
            options: ["sqlite", "postgres"],
            mandatory: true,
          }),
          openQuestion({
            question_id: "q-opt",
            question: "Optional naming style?",
            options: ["kebab-case", "snake_case"],
            mandatory: false,
          }),
        ],
      });
      const { hub } = await mountStudio({ report: mixedReport });

      const approve = screen.getByRole("button", { name: /approve & freeze spec/i });
      expect(approve).toBeDisabled();
      expect(screen.getByTestId("approve-gate")).toHaveTextContent(
        "Answer 1 open question to freeze the spec.",
      );

      // Answering only the mandatory question unlocks freezing immediately.
      await user.click(answerRadio(/Required storage engine/, "sqlite"));
      expect(approve).toBeEnabled();
      expect(screen.queryByTestId("approve-gate")).toBeNull();

      // Optional answer is still submitted when the Commander chooses one.
      await user.click(answerRadio(/Optional naming style/, "kebab-case"));
      await user.click(approve);

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe(CARD_OPTION_APPROVE_AND_FREEZE);
      expect(body.open_question_answers).toEqual([
        { question_id: "q-req", answer: "sqlite" },
        { question_id: "q-opt", answer: "kebab-case" },
      ]);
    });

    test("allows freezing with unanswered optional questions and omits them from the payload", async () => {
      const user = userEvent.setup();
      const optionalOnly = comparisonReport({
        open_questions: [
          openQuestion({
            question_id: "q-opt-only",
            question: "Optional telemetry verbosity?",
            options: ["quiet", "verbose"],
            mandatory: false,
          }),
        ],
      });
      const { hub } = await mountStudio({ report: optionalOnly });

      const approve = screen.getByRole("button", { name: /approve & freeze spec/i });
      expect(approve).toBeEnabled();
      await user.click(approve);

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.open_question_answers).toEqual([]);
    });
  });

  describe("Stage 2 · sending the round back", () => {
    test("Reject & Re-Explore posts the feedback and opens round + 1's exploration", async () => {
      const user = userEvent.setup();
      const { hub } = await mountStudio();

      const reject = screen.getByRole("button", { name: /reject & re-explore \(round \+ 1\)/i });
      // A re-exploration without a reason would just re-spend the same tokens.
      expect(reject).toBeDisabled();

      await user.type(
        screen.getByLabelText(/feedback for the next round/i),
        "drop the drawer, keep the bar",
      );
      expect(reject).toBeEnabled();
      await user.click(reject);

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe("reject_and_re_explore");
      expect(body.note).toBe("drop the drawer, keep the bar");

      await waitFor(() => {
        expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 2");
        expect(screen.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
          "data-step-state",
          "running",
        );
      });
      // Round 1's report is gone: the Commander is not reading a superseded proposal.
      expect(screen.queryByTestId("stat-verified")).toBeNull();
    });

    test("Refine MCP Solution refreshes only the external proposal, in round + 1", async () => {
      const user = userEvent.setup();
      const { hub } = await mountStudio();

      await user.type(screen.getByLabelText(/feedback for the next round/i), "cite the line, not the idea");
      await user.click(screen.getByRole("button", { name: /refine mcp solution \(round \+ 1\)/i }));

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe("refine_mcp_solution");
      expect(body.note).toBe("cite the line, not the idea");

      await waitFor(() => {
        expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 2");
        expect(screen.getByTestId("stage2-step-mcp_solving")).toHaveAttribute(
          "data-step-state",
          "running",
        );
      });
    });

    test("the screen follows the Hub's own sub-state frames", async () => {
      const { sources } = await mountStudio({
        substate: "worker_exploring",
        report: null,
        cards: [],
      });

      expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
      expect(screen.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
        "data-step-state",
        "running",
      );

      sources.latest?.emit("stage2_substate_changed", {
        type: "stage2_substate_changed",
        data: {
          brief_id: "brief-1",
          project_id: "project-1",
          proposal_round: 2,
          from: "worker_exploring",
          to: "mcp_solving",
        },
      });

      await waitFor(() => {
        expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 2");
        expect(screen.getByTestId("stage2-step-mcp_solving")).toHaveAttribute(
          "data-step-state",
          "running",
        );
      });
    });
  });

  describe("Stage 2 · degraded recovery", () => {
    test("Retry MCP re-submits the round and returns the view to MCP solving", async () => {
      const user = userEvent.setup();
      const { hub } = await mountStudio({
        substate: "failed_degraded",
        report: null,
        cards: [recoveryCard()],
      });

      expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
      expect(screen.getByTestId("stage2-degraded-badge")).toBeInTheDocument();
      const banner = screen.getByRole("alert");
      expect(within(banner).getByText(/Retry it, or degrade to a single-proposal DAG/)).toBeTruthy();

      await user.click(within(banner).getByRole("button", { name: /^retry mcp$/i }));

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${RECOVERY_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${RECOVERY_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe("retry_mcp");

      await waitFor(() => {
        expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
        expect(screen.getByTestId("stage2-step-mcp_solving")).toHaveAttribute(
          "data-step-state",
          "running",
        );
      });
    });

    test("Degrade to Single Proposal re-compares the Worker's proposal alone", async () => {
      const user = userEvent.setup();
      const { hub } = await mountStudio({
        substate: "failed_degraded",
        report: null,
        cards: [recoveryCard()],
      });

      await user.click(
        screen.getByRole("button", { name: /degrade to single proposal/i }),
      );

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${RECOVERY_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${RECOVERY_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe("degrade_to_single_proposal");

      await waitFor(() => {
        expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
        expect(screen.getByTestId("stage2-step-worker_comparing")).toHaveAttribute(
          "data-step-state",
          "running",
        );
      });
    });

    test("renders Retry Stage 2 Session recovery banner during worker_exploring when a Worker session fails", async () => {
      const user = userEvent.setup();
      const sessionRecoveryCard = attentionCard({
        card_id: RECOVERY_CARD,
        kind: "degraded_recovery",
        tier: "tier_1",
        title: "Stage 2 exploration failed on round 1",
        question: "Worker explore session exited with status 1; retry this round?",
        options: [
          {
            option_id: CARD_OPTION_RETRY_STAGE2_SESSION,
            label: "Retry Stage 2 Session",
            description: "re-dispatch Stage 2 exploration",
          },
        ],
      });
      const { hub } = await mountStudio({
        substate: "worker_exploring",
        report: null,
        cards: [sessionRecoveryCard],
      });

      expect(STUDIO_RETRY_STAGE2_SESSION).toBe(CARD_OPTION_RETRY_STAGE2_SESSION);
      // Must NOT hide behind "Round 1 is running..."
      expect(screen.queryByText(/Round 1 is running/i)).toBeNull();
      const banner = screen.getByTestId("stage2-session-recovery");
      expect(banner).toHaveTextContent(/Worker explore session exited with status 1/);

      await user.click(within(banner).getByRole("button", { name: /retry stage 2 session/i }));

      await waitFor(() =>
        expect(hub.requestsTo("POST", `${INBOX_PATH}/${RECOVERY_CARD}/resolve`)).toHaveLength(1),
      );
      const body = hub.requestsTo("POST", `${INBOX_PATH}/${RECOVERY_CARD}/resolve`)[0]
        ?.body as ResolveCardRequest;
      expect(body.chosen_option_id).toBe(CARD_OPTION_RETRY_STAGE2_SESSION);
      expect(await screen.findByTestId("stage2-retry-status")).toHaveTextContent(
        /Retry dispatched for Round 1/,
      );
    });

    test("renders Retry Stage 2 Session recovery banner during worker_comparing as well", async () => {
      const sessionRecoveryCard = attentionCard({
        card_id: RECOVERY_CARD,
        kind: "degraded_recovery",
        tier: "tier_1",
        title: "Stage 2 compare failed on round 2",
        question: "Worker compare session timed out.",
        options: [
          {
            option_id: CARD_OPTION_RETRY_STAGE2_SESSION,
            label: "Retry Stage 2 Session",
            description: "re-dispatch comparison",
          },
        ],
      });
      await mountStudio({
        substate: "worker_comparing",
        activeRound: 2,
        report: null,
        cards: [sessionRecoveryCard],
      });

      expect(screen.queryByText(/Round 2 is running/i)).toBeNull();
      expect(screen.getByTestId("stage2-session-recovery")).toHaveTextContent(
        /Worker compare session timed out/,
      );
      expect(
        screen.getByRole("button", { name: /retry stage 2 session/i }),
      ).toBeEnabled();
      expect([
        CARD_OPTION_REJECT_AND_RE_EXPLORE,
        CARD_OPTION_REFINE_MCP_SOLUTION,
        CARD_OPTION_RETRY_MCP,
        CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
      ]).toHaveLength(4);
    });
  });
});

/** The radio button `option` of the question group matching `question`. */
function answerRadio(question: RegExp, option: string): HTMLElement {
  const group = screen.getByRole("group", { name: question });
  return within(group).getByRole("radio", { name: option });
}

describe("SpecStudio helpers", () => {
  test("validateTicketDag names the defects an in-place edit can introduce", () => {
    expect(validateTicketDag(ticketDagDraft())).toEqual([]);

    const cyclic = ticketDagDraft({
      tickets: [
        ticketDraftItem({ depends_on: ["T2"] }),
        ticketDraftItem({ depends_on: ["T1"], ticket_id: "T2" }),
      ],
    });
    expect(validateTicketDag(cyclic)).toEqual(["The draft has a dependency cycle: T1 → T2 → T1."]);

    expect(
      validateTicketDag(ticketDagDraft({ tickets: [ticketDraftItem({ depends_on: ["T9"] })] })),
    ).toEqual(["T1: depends on unknown ticket T9."]);

    expect(
      validateTicketDag(ticketDagDraft({ tickets: [ticketDraftItem(), ticketDraftItem()] })),
    ).toEqual(["T1: duplicate ticket id."]);

    expect(
      validateTicketDag(
        ticketDagDraft({
          tickets: [
            ticketDraftItem({ owned_paths: ["  "] }),
            ticketDraftItem({ ticket_id: "T2", verify_cmds: [] }),
          ],
        }),
      ),
    ).toEqual(["T1: owned_paths must not be empty.", "T2: verify_cmds must not be empty."]);

    expect(validateTicketDag(ticketDagDraft({ tickets: [] }))).toEqual([
      "The draft has no tickets.",
    ]);
  });

  test("realityCheckCounts counts every verdict, including the one the bar hides at zero", () => {
    expect(realityCheckCounts(comparisonReport())).toEqual({
      verified: 1,
      conflict: 1,
      infeasible: 1,
      missing_dep: 0,
    });
    const withMissing = comparisonReport({
      reality_checks: [realityCheck({ verdict: "missing_dep" }), realityCheck()],
    });
    expect(realityCheckCounts(withMissing)).toMatchObject({ missing_dep: 1, verified: 1 });
  });

  test("omits Refine MCP Solution on fast-track and degraded single-proposal rounds", async () => {
    await mountStudio({
      report: comparisonReport({
        fast_track: true,
        degraded_single_proposal: true,
        mcp_proposal: null,
      }),
      cards: [
        gateCard({
          options: [
            { option_id: "approve_and_freeze", label: "Approve & Freeze Spec", description: "" },
            { option_id: "reject_and_re_explore", label: "Reject & Re-Explore", description: "" },
          ],
        }),
      ],
    });

    expect(screen.getByRole("button", { name: /reject & re-explore/i })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /refine mcp solution/i })).toBeNull();
  });

  test("Stage 2 renders the Sticky Decision Bar and supports zh-CN localization", async () => {
    const { setLocale } = await import("../src/i18n");
    try {
      await mountStudio({ substate: "wait_decision", activeRound: 1 });

      expect(screen.getByTestId("sticky-decision-bar")).toBeInTheDocument();

      act(() => {
        setLocale("zh-CN");
      });
      expect(screen.getByRole("button", { name: "批准并冻结规格" })).toBeInTheDocument();
      expect(screen.getByTestId("raw-proposals-disclosure")).toBeInTheDocument();
    } finally {
      setLocale("en");
    }
  });

  test("Stage 2 follows D-BW7 order and collapses TicketDAG, MCP comparison, and raw proposals by default", async () => {
    await mountStudio({ substate: "wait_decision", activeRound: 1 });

    const ticketDag = screen.getByTestId("ticket-dag-disclosure") as HTMLDetailsElement;
    const mcpDisclosure = screen.getByTestId("mcp-comparison-disclosure") as HTMLDetailsElement;
    const synthSummary = screen.getByTestId("synthesized-summary-panel");
    const rawDisclosure = screen.getByTestId("raw-proposals-disclosure") as HTMLDetailsElement;
    const questionsHeading = screen.getByRole("heading", { name: "Open questions" });

    expect(ticketDag.open).toBe(false);
    expect(mcpDisclosure.open).toBe(false);
    expect(rawDisclosure.open).toBe(false);

    // D-BW7 DOM order: open questions -> synthesized summary -> ticket DAG -> MCP comparison -> raw proposals
    expect(
      questionsHeading.compareDocumentPosition(synthSummary) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      synthSummary.compareDocumentPosition(ticketDag) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      ticketDag.compareDocumentPosition(mcpDisclosure) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      mcpDisclosure.compareDocumentPosition(rawDisclosure) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  test("Stage 2 conversational grill renders chat_turns across running and wait_grill_answer, disables empty reply, and submits reply_grill / wrap_up_grill", async () => {
    const grillCard: AttentionCard = {
      ...gateCard(),
      card_id: "card-grill-1",
      kind: "stage2_grill",
      title: "Stage 2 grill",
      question: "请问需要支持多分支并发吗？",
      options: [
        {
          option_id: "reply_grill",
          label: "Send Reply",
          description: "Continue exploring",
        },
        {
          option_id: "wrap_up_grill",
          label: "Wrap Up",
          description: "Generate spec and tickets",
        },
      ],
    };

    const user = userEvent.setup();
    const { hub } = await mountStudio({
      substate: "wait_grill_answer",
      activeRound: 1,
      report: null,
      cards: [grillCard],
      roundOverride: {
        chat_turns: [
          {
            turn_index: 1,
            role: "assistant",
            content: "请问需要支持多分支并发吗？",
            created_at_ms: 1_732_000_000_000,
            rolled_back_paths: ["src/lib.rs"],
          },
        ],
      },
    });

    expect(screen.getByTestId("grill-review-panel")).toBeInTheDocument();
    expect(screen.getByText("请问需要支持多分支并发吗？")).toBeInTheDocument();
    expect(screen.getByTestId("grill-turn-rollback-1")).toBeInTheDocument();

    const sendBtn = screen.getByTestId("grill-send-reply-btn");
    expect(sendBtn).toBeDisabled();

    await user.type(screen.getByTestId("grill-reply-input"), "需要支持");
    expect(sendBtn).toBeEnabled();

    await user.click(sendBtn);
    await waitFor(() =>
      expect(hub.requestsTo("POST", `${INBOX_PATH}/card-grill-1/resolve`)).toHaveLength(1),
    );
    expect(hub.requestsTo("POST", `${INBOX_PATH}/card-grill-1/resolve`)[0]?.body).toEqual({
      chosen_option_id: "reply_grill",
      note: "需要支持",
    });
  });

  test("SpecSnapshotGatePanel renders read-only spec.md, tickets, domain_doc_diff, and supports approve_and_freeze / return_to_grill", async () => {
    const user = userEvent.setup();
    const snapshotGate: AttentionCard = {
      ...gateCard(),
      card_id: "card-snap-gate",
      kind: "stage2_spec_gate",
      options: [
        { option_id: "approve_and_freeze", label: "Approve", description: "Freeze" },
        { option_id: "return_to_grill", label: "Return", description: "Revise" },
      ],
    };

    const { hub } = await mountStudio({
      substate: "wait_decision",
      activeRound: 1,
      report: null,
      cards: [snapshotGate],
      roundOverride: {
        chat_turns: [
          {
            turn_index: 1,
            role: "assistant",
            content: "已分析仓库。",
            created_at_ms: 1_732_000_000_000,
            rolled_back_paths: [],
          },
        ],
        spec_snapshot: {
          brief_id: "brief-1",
          proposal_round: 1,
          integration_branch: "panel/brief-1/integration",
          head_commit_sha: "abc1234",
          spec_path: ".scratch/brief-1/spec.md",
          spec_markdown: "# 完整 Spec 文档\n包含架构与接口说明。",
          tickets: [
            {
              number: "01",
              slug: "core",
              title: "核心实现",
              status: "ready-for-agent",
              blocked_by: [],
              path: ".scratch/brief-1/issues/01-core.md",
              markdown: "# 01: 核心实现\n验收标准...",
            },
          ],
          domain_doc_commit_sha: "def56789",
          domain_doc_diff: "diff --git a/GLOSSARY.md b/GLOSSARY.md\n+Term: Foo",
        },
      },
    });

    expect(screen.getByTestId("spec-snapshot-gate-panel")).toBeInTheDocument();
    expect(screen.getByTestId("snapshot-spec-markdown")).toHaveTextContent("完整 Spec 文档");
    expect(screen.getByTestId("snapshot-ticket-01")).toBeInTheDocument();
    expect(screen.getByTestId("snapshot-domain-commit-sha")).toHaveTextContent("def56789");

    await user.click(screen.getByTestId("toggle-return-to-grill-btn"));
    const submitReturn = screen.getByTestId("submit-return-to-grill-btn");
    expect(submitReturn).toBeDisabled();

    await user.type(screen.getByTestId("return-to-grill-input"), "补充验收命令");
    expect(submitReturn).toBeEnabled();
    await user.click(submitReturn);

    await waitFor(() =>
      expect(hub.requestsTo("POST", `${INBOX_PATH}/card-snap-gate/resolve`)).toHaveLength(1),
    );
    expect(hub.requestsTo("POST", `${INBOX_PATH}/card-snap-gate/resolve`)[0]?.body).toEqual({
      chosen_option_id: "return_to_grill",
      note: "补充验收命令",
    });
  });

  test("OpenQuestionPicker badges recommended option and supports custom answer when allow_custom_answer is true", async () => {
    const user = userEvent.setup();
    const { hub } = await mountStudio({
      report: comparisonReport({
        open_questions: [
          {
            question_id: "q-rec",
            question: "Which cache?",
            options: ["Redis", "In-memory"],
            mandatory: true,
            recommended: "In-memory",
            allow_custom_answer: true,
          },
        ],
      }),
    });

    const group = screen.getByRole("group", { name: /Which cache\?/i });
    const recLabel = within(group).getByText("In-memory").closest("label");
    expect(recLabel).toHaveAttribute("data-recommended", "true");
    expect(within(group).getByText("Recommended")).toBeInTheDocument();

    const approveBtn = screen.getByRole("button", { name: "Approve & Freeze Spec" });
    expect(approveBtn).toBeDisabled();

    const customInput = within(group).getByLabelText(/Custom answer for Which cache\?/i);
    await user.type(customInput, "SQLite WAL");
    expect(approveBtn).toBeEnabled();

    await user.click(approveBtn);
    await waitFor(() =>
      expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
    );
    const body = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0]
      ?.body as ResolveCardRequest;
    expect(body.open_question_answers).toEqual([
      { question_id: "q-rec", answer: "SQLite WAL" },
    ]);
  });

  test("SpecStudio renders DomainDocDraft previews, SpecQuery drawer, and full TicketDagEditor CRUD", async () => {
    const user = userEvent.setup();
    const { hub, sources } = await mountStudio({
      report: comparisonReport({
        open_questions: [],
        domain_doc_draft: {
          glossary_updates: [
            { term: "SpecQuery", section: "Stage 2", definition: "Read-only pi query." },
          ],
          adr_drafts: [
            {
              filename: "0016-spec-query.md",
              title: "ADR-0016: SpecQuery",
              status: "Proposed",
              context: "Need spec summaries.",
              decision: "Use read-only pi.",
              consequences: ["Zero round invalidation"],
            },
          ],
        },
      }),
    });
    hub.reply("POST", "/api/v1/briefs/brief-1/spec-query", {
      query_id: "sq-1",
      brief_id: "brief-1",
      cmd_id: "cmd-sq-1",
    });

    // DomainDocDraft preview
    const domainPanel = screen.getByTestId("domain-doc-draft-disclosure");
    expect(within(domainPanel).getByText("SpecQuery")).toBeInTheDocument();
    expect(within(domainPanel).getByText("ADR-0016: SpecQuery")).toBeInTheDocument();
    expect(within(domainPanel).getByText("0016-spec-query.md")).toBeInTheDocument();

    // SpecQuery drawer
    await user.click(screen.getByTestId("toggle-spec-query"));
    const drawer = screen.getByTestId("spec-query-drawer");
    await user.click(within(drawer).getByRole("button", { name: "Summarize Spec" }));
    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/briefs/brief-1/spec-query")).toHaveLength(1),
    );
    expect(await within(drawer).findByTestId("spec-query-pending")).toBeInTheDocument();

    sources.latest?.emit("spec_query_answered", {
      type: "spec_query_answered",
      data: {
        project_id: "project-1",
        result: {
          query_id: "sq-1",
          brief_id: "brief-1",
          question: "Summarize the current spec, ticket DAG, and domain doc updates.",
          answer: "Spec defines 2 tickets and 1 ADR.",
          cited_files: [".scratch/brief-1/spec.md", "GLOSSARY.md"],
          answered_at_ms: 999,
        },
      },
    });
    expect(await within(drawer).findByTestId("spec-query-item-sq-1")).toHaveTextContent(
      "Spec defines 2 tickets and 1 ADR.",
    );
    // Active round remains wait_decision (not invalidated).
    expect(screen.getByTestId("stage2-round-badge")).toHaveTextContent("Round 1");
    expect(screen.getByTestId("stage2-step-wait_decision")).toHaveAttribute(
      "data-step-state",
      "waiting_human",
    );

    // Full TicketDagEditor CRUD: edit title, add ticket, delete ticket, then freeze.
    await user.clear(screen.getByLabelText("T1 title"));
    await user.type(screen.getByLabelText("T1 title"), "Updated Auth Title");
    await user.click(screen.getByTestId("add-ticket-button"));
    expect(screen.getByTestId("ticket-draft-T-3")).toBeInTheDocument();
    await user.type(screen.getByLabelText("T-3 title"), "Extra Ticket");
    await user.type(screen.getByLabelText("T-3 verify_cmds"), "pnpm test");
    await user.type(screen.getByLabelText("T-3 owned_paths"), "src/**");

    await user.click(screen.getByLabelText("Delete T2"));
    expect(screen.queryByTestId("ticket-draft-T2")).toBeNull();

    await user.click(screen.getByRole("button", { name: "Approve & Freeze Spec" }));
    await waitFor(() =>
      expect(hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)).toHaveLength(1),
    );
    const freezeBody = hub.requestsTo("POST", `${INBOX_PATH}/${GATE_CARD}/resolve`)[0]
      ?.body as ResolveCardRequest;
    expect(freezeBody.ticket_dag?.tickets.map((t) => t.ticket_id)).toEqual(["T1", "T-3"]);
    expect(freezeBody.ticket_dag?.tickets[0]?.title).toBe("Updated Auth Title");
    expect(freezeBody.ticket_dag?.tickets[1]?.title).toBe("Extra Ticket");
  });

  test("Stage 1 baseline refresh button re-reads projects and updates HEAD SHA", async () => {
    const user = userEvent.setup();
    const { hub } = await mountStudio({ briefId: null });

    expect(screen.getByText(/HEAD 958c7b4/)).toBeInTheDocument();
    expect(screen.getByTestId("project-health-panel")).toHaveTextContent(
      /Project harness & prompt checks passed/,
    );

    hub.reply("POST", "/api/v1/projects/project-1/inspect", {
      project_id: "project-1",
      worker_id: "w-1",
      queued: true,
    });
    hub.reply("GET", "/api/v1/projects", [
      projectResponse({
        baseline_commit_sha: "deadbeef123",
        baseline_facts: repoBaselineFacts({
          head_commit_sha: "deadbeef123",
          health_findings: [
            {
              code: "missing_acceptance_cmds",
              severity: "warning",
              summary: "No acceptance_cmds configured",
            },
          ],
        }),
      }),
    ]);

    await user.click(screen.getByTestId("refresh-baseline-btn"));
    expect(await screen.findByText(/HEAD deadbee/)).toBeInTheDocument();
    expect(screen.getByTestId("project-health-panel")).toHaveTextContent(
      /No acceptance_cmds configured/,
    );
    expect(hub.requestsTo("POST", "/api/v1/projects/project-1/inspect")).toHaveLength(1);
  });

  test("SpecQueryDrawer renders error banner and clears spinner when spec_query_answered carries an error", async () => {
    const user = userEvent.setup();
    const { hub, sources } = await mountStudio({ report: comparisonReport({ open_questions: [] }) });
    hub.reply("POST", "/api/v1/briefs/brief-1/spec-query", {
      query_id: "sq-fail-1",
      brief_id: "brief-1",
      cmd_id: "cmd-sq-fail-1",
    });

    await user.click(screen.getByTestId("toggle-spec-query"));
    const drawer = screen.getByTestId("spec-query-drawer");
    await user.click(within(drawer).getByRole("button", { name: "Summarize Spec" }));
    expect(await within(drawer).findByTestId("spec-query-pending")).toBeInTheDocument();

    sources.latest?.emit("spec_query_answered", {
      type: "spec_query_answered",
      data: {
        project_id: "project-1",
        result: {
          query_id: "sq-fail-1",
          brief_id: "brief-1",
          question: "Summarize the current spec, ticket DAG, and domain doc updates.",
          answer: "",
          cited_files: [],
          answered_at_ms: 1001,
          error: "read-only pi exited with status 1",
        },
      },
    });

    expect(
      await within(drawer).findByTestId("spec-query-error-sq-fail-1"),
    ).toHaveTextContent("read-only pi exited with status 1");
    expect(within(drawer).queryByTestId("spec-query-pending")).toBeNull();
  });

  test("Cancel Requirement confirms, posts /cancel, and displays cancelled banner", async () => {
    const user = userEvent.setup();
    const { hub } = await mountStudio({ report: comparisonReport({ open_questions: [] }) });
    hub.reply("POST", "/api/v1/briefs/brief-1/cancel", {
      brief_id: "brief-1",
      stage: "cancelled",
      closed_card_ids: [GATE_CARD],
    });

    await user.click(screen.getByTestId("cancel-brief-btn"));
    const dialog = screen.getByTestId("cancel-brief-confirm");
    await user.click(within(dialog).getByRole("button", { name: "Confirm cancellation" }));

    await waitFor(() =>
      expect(hub.requestsTo("POST", "/api/v1/briefs/brief-1/cancel")).toHaveLength(1),
    );
    expect(await screen.findByTestId("brief-cancelled-banner")).toBeInTheDocument();
  });
});
