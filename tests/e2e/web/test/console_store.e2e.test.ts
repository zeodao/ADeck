/**
 * The console leg of the end-to-end suite.
 *
 * `panel-web`'s state layer is driven against a **real `panel-hub` process** — not a mock transport.
 * The console logs in over the Hub's REST surface, subscribes to its SSE stream, and renders the
 * stages from the frames the Hub actually publishes. The Worker side is scripted here in TypeScript,
 * exactly as the Rust leg scripts the *agent*: it uploads the same `WorkerEvent`s through the same
 * bearer-authenticated routes, so what the console sees is what a Hub with a live Worker publishes.
 *
 * Covered here, live in **one uninterrupted SSE session** (no forced reconnect until the final
 * healing check):
 *
 * * the Stage 1 `baseline_scanned` frame lands on the project;
 * * the Attention Inbox arrives ranked by `priority_score` and its cards leave the store on the
 *   Hub's own `attention_card_resolved` frame — including the `FreezeSpec` spec gate;
 * * the Spec Studio's mandatory `open_questions` gate and the frozen ticket DAG are what the
 *   Hub's read model returns, so "approve" is gated by real data rather than a fixture;
 * * Stage 3 ticket progression, including a Phase A repair that advances `retry_count`;
 * * the sign-off stage sees the `Stage4SignOff` card and the persisted, sanitized
 *   `AcceptanceBundle` (ADR 0008: the console reads it over REST);
 * * finally, a deliberately dropped stream re-reads the Hub's snapshot on reconnect.
 *
 * The requirement is `fast_track = true`, so Stage 2.2 has no external proposal to wait for: the
 * blind `solution-mcp` round — and the zero-`WorkerProposal` redline around it — is driven end to
 * end by the Rust scenarios, and the console's frames are identical either way. That this leg has its
 * own sandbox (its own Hub process, a TypeScript-scripted Worker, no Git repository) rather than the
 * Rust scenarios' one is a recorded decision: `docs/adr/0010-…` §"The console leg has its own sandbox".
 */
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterAll, beforeAll, describe, expect, test } from "vitest";

import { PanelClient } from "panel-web-src/api/client";
import { SseStore, isOpenCard, selectOpenCards } from "panel-web-src/api/sse_store";

import { FetchEventSource } from "./sse_transport";

const ADMIN_USERNAME = "commander";
const ADMIN_PASSWORD = "console-e2e-password";
const BRIEF_ID = "brief-console-01";

interface RunningHub {
  baseUrl: string;
  workerId: string;
  nodeToken: string;
  child: ChildProcess;
  dir: string;
}

let hub: RunningHub;
let cookies: Map<string, string>;
let client: PanelClient;
let projectId: string;
let sequence = 0;

/**
 * The `panel-hub` executable `cargo` produced, wherever the profile and `CARGO_TARGET_DIR` put it.
 *
 * `cargo build --message-format=json` reports the artifact's own path, so this leg obeys a custom
 * `CARGO_TARGET_DIR`, a `--release` profile or a `target/<triple>` split instead of guessing
 * `target/debug`. It also means the ticket's `pnpm -r test` needs a Rust toolchain: recorded in
 * `tests/e2e/README.md` (deviation 5) and `docs/adr/0010-…` (the console paragraph).
 */
function buildHub(repoRoot: string): string {
  const build = spawnSync(
    "cargo",
    ["build", "-p", "panel-hub", "--bin", "panel-hub", "--message-format=json-render-diagnostics"],
    { cwd: repoRoot, encoding: "utf8" },
  );
  expect(build.status, `cargo build failed: ${build.stderr}`).toBe(0);
  const artifact = build.stdout
    .split("\n")
    .filter((line) => line.startsWith("{"))
    .map((line) => JSON.parse(line) as { reason?: string; executable?: string | null })
    .find((message) => message.reason === "compiler-artifact" && message.executable != null);
  expect(artifact?.executable, `cargo reported no panel-hub executable: ${build.stdout}`).toBeTruthy();
  return artifact?.executable as string;
}

/** Build the Hub binary once and start it against a throwaway database. */
async function startHub(): Promise<RunningHub> {
  const repoRoot = new URL("../../../../", import.meta.url).pathname;
  const hubBinary = buildHub(repoRoot);

  const dir = mkdtempSync(join(tmpdir(), "panel-hub-e2e-"));
  const child = spawn(hubBinary, [], {
    cwd: dir,
    env: {
      ...process.env,
      PANEL_HUB_DB: join(dir, "panel-hub.sqlite3"),
      PANEL_HUB_BIND: "127.0.0.1:0",
      PANEL_HUB_ADMIN_USERNAME: ADMIN_USERNAME,
      PANEL_HUB_ADMIN_PASSWORD: ADMIN_PASSWORD,
      PANEL_HUB_TARGET_BRANCH: "main",
      // The Stage 2 engine must be attached for any Stage 2 event to apply. A fast-track brief never
      // calls `solution-mcp`, so the endpoint stays unused — the standard dual-proposal path (and
      // its blind-call redline) is the Rust suite's.
      PANEL_HUB_SOLUTION_MCP_URL: "http://127.0.0.1:9/mcp",
      PANEL_HUB_SOLUTION_MCP_TOKEN: "unused-in-the-console-leg",
    },
    stdio: ["ignore", "pipe", "pipe"],
  });

  const baseUrl = await new Promise<string>((resolve, reject) => {
    let buffer = "";
    const timer = setTimeout(() => reject(new Error(`panel-hub did not boot: ${buffer}`)), 60_000);
    child.stdout?.on("data", (chunk: Buffer) => {
      buffer += chunk.toString();
      const match = /listening on http:\/\/(127\.0\.0\.1:\d+)/.exec(buffer);
      if (!match) return;
      clearTimeout(timer);
      resolve(`http://${match[1]}`);
    });
    child.stderr?.on("data", (chunk: Buffer) => {
      buffer += chunk.toString();
    });
    child.on("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.on("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`panel-hub exited with ${code}: ${buffer}`));
    });
  });

  return { baseUrl, workerId: "", nodeToken: "", child, dir };
}

/** The console's `fetch`: the browser's cookie jar, spelled out. */
function consoleFetch(jar: Map<string, string>): typeof globalThis.fetch {
  return (async (input: RequestInfo | URL, init: RequestInit = {}) => {
    const headers = new Headers(init.headers);
    const cookie = [...jar.entries()].map(([name, value]) => `${name}=${value}`).join("; ");
    if (cookie) headers.set("cookie", cookie);
    const response = await globalThis.fetch(input, { ...init, headers });
    for (const setCookie of response.headers.getSetCookie()) {
      const pair = setCookie.split(";")[0] ?? "";
      const index = pair.indexOf("=");
      if (index > 0) jar.set(pair.slice(0, index), pair.slice(index + 1));
    }
    return response;
  }) as typeof globalThis.fetch;
}

/** The Worker-island routes the scripted Worker uploads through. */
async function uploadEvents(events: Record<string, unknown>[]): Promise<Response> {
  return globalThis.fetch(`${hub.baseUrl}/api/v1/worker/events`, {
    method: "POST",
    headers: {
      authorization: `Bearer ${hub.nodeToken}`,
      "content-type": "application/json",
    },
    body: JSON.stringify({
      worker_id: hub.workerId,
      ack_cmd_ids: [],
      events: events.map((event) => {
        sequence += 1;
        return {
          seq_id: sequence,
          worker_id: hub.workerId,
          emitted_at_ms: 1_732_000_000_000 + sequence,
          event,
        };
      }),
    }),
  });
}

/** A `ProposalBody` with the required premises. */
function proposalBody() {
  return {
    understanding: "add the alpha feature flag",
    architecture_changes: ["one feature function per module"],
    interface_and_data_flow: "panel -> alpha",
    ux_or_interaction_design: "no console change",
    assumptions: [{ statement: "alpha compiles standalone", provenance: "verified_in_repo" }],
    risks_and_mitigations: [{ risk: "an out-of-bounds edit", mitigation: "owned_paths" }],
    estimated_scope: {
      complexity: "small",
      modules_touched: ["<REPO_ROOT>/crates/alpha"],
      estimated_ticket_count: 2,
    },
  };
}

/** The fast-track `ComparisonReport` for round 1, with the mandatory question unresolved. */
function comparisonReport(headCommitSha: string, briefId = BRIEF_ID) {
  return {
    schema_version: "stage2.v2",
    project_id: projectId,
    brief_id: briefId,
    proposal_round: 1,
    parent_round: null,
    head_commit_sha: headCommitSha,
    fast_track: true,
    worker_proposal: proposalBody(),
    mcp_proposal: null,
    reality_checks: [],
    mcp_steelman_strengths: [],
    adopted_from_mcp: [],
    rejected_from_mcp: [],
    synthesized_proposal: proposalBody(),
    execution_plan: {
      brief_id: briefId,
      tickets: ["T1", "T2"].map((ticketId, index) => ({
        ticket_id: ticketId,
        title: `implement ${ticketId}`,
        objective: "add one feature function",
        depends_on: index === 0 ? [] : ["T1"],
        owned_paths: [`crates/${ticketId.toLowerCase()}/**`],
        shared_readonly_paths: [],
        verify_cmds: ["bash scripts/check.sh crates/alpha/src/lib.rs alpha_feature"],
        acceptance_criteria: ["the module carries its marker"],
      })),
    },
    open_questions: [
      {
        question_id: "q-alpha-module",
        question: "May the flag live in the existing alpha module?",
        options: ["yes", "no"],
        mandatory: true,
        answer: null,
      },
    ],
  };
}

/** A passing `VerifyReport`. */
function verifyReport(ticketId: string, phase: string) {
  return {
    ticket_id: ticketId,
    phase,
    results: [
      { command: "bash scripts/check.sh", exit_code: 0, duration_ms: 4, log_tail: "check: ok" },
    ],
    passed: true,
    ran_at_ms: 1_732_000_000_000,
  };
}

beforeAll(async () => {
  hub = await startHub();
  cookies = new Map();
  client = new PanelClient({ baseUrl: hub.baseUrl, fetch: consoleFetch(cookies) });
  await client.login({ username: ADMIN_USERNAME, password: ADMIN_PASSWORD });
  const issued = await client.issueWorkerToken({ name: "work-console-01" });
  hub.workerId = issued.worker_id;
  hub.nodeToken = issued.node_token;
  const project = await client.createProject({ name: "console-e2e", worker_id: hub.workerId });
  projectId = project.project_id;
});

afterAll(() => {
  hub?.child.kill("SIGKILL");
  if (hub?.dir) rmSync(hub.dir, { recursive: true, force: true });
});

describe("the console state store against a real Hub", () => {
  test("the pipeline renders, decisions leave the inbox, and a reconnect heals the store", async () => {
    const cookie = [...cookies.entries()].map(([name, value]) => `${name}=${value}`).join("; ");
    const store = new SseStore({
      client,
      createEventSource: (url) => new FetchEventSource(url, { cookie }),
      backoffBaseMs: 50,
      backoffMaxMs: 200,
    });
    await store.connect();
    expect(store.getState().connection).toBe("live");

    // -- Stage 1: the Worker's baseline reaches the store live ---------------
    const baselineSha = "1".repeat(40);
    expectStatus(
      await uploadEvents([
        {
          type: "baseline_scanned",
          data: {
            facts: {
              project_id: projectId,
              head_commit_sha: baselineSha,
              tech_stack: ["rust"],
              module_topology: [
                { path: "<REPO_ROOT>/crates/alpha", summary: "alpha module", depends_on: [] },
              ],
              build_and_test_cmds: ["cargo test"],
              scanned_at_ms: 1_732_000_000_000,
            },
          },
        },
      ]),
    );
    await waitFor(
      () => store.getState().projectsById[projectId]?.baseline_commit_sha === baselineSha,
      "the Stage 1 baseline frame",
    );
    // -- Stage 1/2: the brief, and the fast-track comparison -----------------
    const headCommitSha = "0".repeat(40);
    await client.createBrief(projectId, {
      head_commit_sha: headCommitSha,
      brief: {
        project_id: projectId,
        brief_id: BRIEF_ID,
        title: "console leg",
        goal: "prove the console renders the pipeline",
        target_modules: ["<REPO_ROOT>/crates/alpha"],
        constraints: ["stay inside owned_paths"],
        fast_track: true,
        created_at_ms: 1_732_000_000_000,
      },
    });
    expectStatus(
      await uploadEvents([
        {
          type: "stage2_explore_completed",
          data: {
            brief_id: BRIEF_ID,
            proposal_round: 1,
            repo_facts: {
              brief_id: BRIEF_ID,
              head_commit_sha: headCommitSha,
              public_contracts: [
                {
                  path: "<REPO_ROOT>/crates/alpha/src/lib.rs",
                  item_kind: "function",
                  signature: "pub fn alpha_base() -> u32",
                },
              ],
              constraints_and_debt: ["the modules stay independent"],
            },
            worker_proposal: proposalBody(),
          },
        },
      ])
    );
    expectStatus(
      await uploadEvents([
        {
          type: "stage2_compare_completed",
          data: { brief_id: BRIEF_ID, proposal_round: 1, report: comparisonReport(headCommitSha) },
        },
      ])
    );

    // -- the spec gate arrives as a card frame ------------------------------
    const gate = await waitForCard(store, "stage2_spec_gate");
    expect(selectOpenCards(store.getState()).every(isOpenCard)).toBe(true);

    // -- approving the gate closes the card through the Hub's own frame -----
    const resolved = await client.resolveCard(gate.card_id, {
      chosen_option_id: "approve_and_freeze",
      open_question_answers: [{ question_id: "q-alpha-module", answer: "yes" }],
      note: "console approved the small spec",
    });
    expect(resolved.dispatched_ticket_ids.length).toBeGreaterThan(0);
    expect((await client.inbox()).cards).toEqual([]);

    // The freeze route publishes `attention_card_resolved` for the gate, so the card leaves the store
    // live — one uninterrupted SSE session, no reconnect snapshot.
    await waitFor(
      () => store.getState().attentionCardsById[gate.card_id] === undefined,
      "the spec gate's attention_card_resolved frame",
    );
    expect(store.getState().connection).toBe("live");
    const round = store.getState().roundsByBriefId[BRIEF_ID];
    const questions = round?.comparison_report?.open_questions ?? [];
    expect(questions.some((question) => question.mandatory)).toBe(true);
    expect(round?.comparison_report?.execution_plan.tickets.length).toBe(2);

    // -- Stage 3: the frozen tickets arrive on the board as live frames -----
    await waitFor(
      () => Object.keys(store.getState().ticketsByBriefId[BRIEF_ID] ?? {}).length === 2,
      "the frozen tickets' live frames",
    );
    const board = store.getState().ticketsByBriefId[BRIEF_ID] ?? {};
    expect(Object.keys(board).sort()).toEqual(["T1", "T2"]);
    expect(board.T1?.status).toBe("ready");

    expectStatus(
      await uploadEvents([
        {
          type: "ticket_status_changed",
          data: {
            brief_id: BRIEF_ID,
            ticket_id: "T1",
            from: "ready",
            to: "running",
            verify_report: null,
            repair_count: null,
          },
        },
      ])
    );
    await waitFor(
      () => store.getState().ticketsByBriefId[BRIEF_ID]?.T1?.status === "running",
      "T1 moved to running",
    );

    // -- Stage 3: a Phase A repair advances `retry_count` live ---------------
    expectStatus(
      await uploadEvents([
        {
          type: "ticket_status_changed",
          data: {
            brief_id: BRIEF_ID,
            ticket_id: "T1",
            from: "running",
            to: "verifying_ticket",
            verify_report: null,
            repair_count: null,
          },
        },
        {
          type: "ticket_status_changed",
          data: {
            brief_id: BRIEF_ID,
            ticket_id: "T1",
            from: "verifying_ticket",
            to: "running",
            verify_report: { ...verifyReport("T1", "phase_a"), passed: false },
            repair_count: 1,
          },
        },
      ]),
    );
    await waitFor(
      () => {
        const ticket = store.getState().ticketsByBriefId[BRIEF_ID]?.T1;
        return ticket?.status === "running" && ticket.retry_count === 1;
      },
      "T1's Phase A repair (retry_count = 1)",
    );

    // -- Stage 4: the bundle, then the sign-off card ------------------------
    const head = "2".repeat(40);
    expectStatus(
      await uploadEvents([
        {
          type: "ticket_status_changed",
          data: {
            brief_id: BRIEF_ID,
            ticket_id: "T1",
            from: "running",
            to: "verifying_ticket",
            verify_report: null,
            repair_count: null,
          },
        },
        {
          type: "ticket_status_changed",
          data: {
            brief_id: BRIEF_ID,
            ticket_id: "T1",
            from: "verifying_ticket",
            to: "merging_integration",
            verify_report: null,
            repair_count: null,
          },
        },
        {
          type: "ticket_succeeded",
          data: {
            ticket_id: "T1",
            integration_commit_sha: head,
            verify_report: verifyReport("T1", "phase_b"),
          },
        },
        {
          type: "ticket_status_changed",
          data: {
            brief_id: BRIEF_ID,
            ticket_id: "T2",
            from: "ready",
            to: "running",
            verify_report: null,
            repair_count: null,
          },
        },
        {
          type: "ticket_succeeded",
          data: {
            ticket_id: "T2",
            integration_commit_sha: head,
            verify_report: verifyReport("T2", "phase_b"),
          },
        },
        {
          type: "acceptance_bundle_ready",
          data: {
            bundle: {
              project_id: projectId,
              brief_id: BRIEF_ID,
              head_commit_sha: head,
              integration_branch: `panel/${BRIEF_ID}/integration`,
              file_diffs: [
                { path: "<REPO_ROOT>/crates/alpha/src/lib.rs", additions: 3, deletions: 0 },
              ],
              contract_diffs: [],
              ticket_reports: [verifyReport("T1", "phase_a"), verifyReport("T2", "phase_b")],
              global_verify_report: {
                ticket_id: null,
                phase: "global_acceptance",
                results: [],
                passed: true,
                ran_at_ms: 1_732_000_000_000,
              },
              generated_at_ms: 1_732_000_000_000,
            },
          },
        },
      ])
    );
    // -- the inbox ranks: two open cards, ranked against the Hub's own order --
    //
    // Rank-order evidence needs at least two open cards with distinct scores, so a second requirement
    // is driven to its own Stage 2 gate while this one waits at its sign-off. The store's order is
    // compared with the Hub's own `GET /api/v1/attention-inbox` answer — an independent source, not a
    // sorted copy of the array the selector just produced (which only restates the selector).
    await openSecondRequirement();
    await waitForCard(store, "stage2_spec_gate");
    const signoff = await waitForCard(store, "stage4_sign_off");
    // Stage 4 reaches the store live: the brief advanced to `accept` without a reconnect.
    expect(store.getState().connection).toBe("live");
    await waitFor(
      () => store.getState().projectsById[projectId]?.current_stage === "accept",
      "the project_stage_changed → accept frame",
    );
    const hubCards = (await client.inbox()).cards;
    expect(hubCards.map((card) => card.kind).sort()).toEqual(["stage2_spec_gate", "stage4_sign_off"]);
    // The score carries a saturating wait-age term recomputed per request, so the two reads cannot
    // agree to the last bit — what they must agree on is the *order*, and the scores must be distinct
    // for that order to mean anything.
    const hubScores = hubCards.map((card) => card.priority_score);
    expect(new Set(hubScores).size).toBe(hubCards.length);
    expect(hubScores[0]).toBeGreaterThan(hubScores[1] as number);
    const ranked = selectOpenCards(store.getState());
    expect(ranked.map((card) => card.card_id)).toEqual(hubCards.map((card) => card.card_id));
    for (let index = 1; index < ranked.length; index += 1) {
      expect(ranked[index - 1]?.priority_score).toBeGreaterThanOrEqual(
        ranked[index]?.priority_score as number,
      );
    }
    const persisted = await client.acceptanceBundle(BRIEF_ID);
    expect(persisted.bundle?.head_commit_sha).toBe(head);
    expect(
      persisted.bundle?.file_diffs.every((diff) => diff.path.startsWith("<REPO_ROOT>/")),
    ).toBe(true);

    // -- a dropped stream re-reads the snapshot ----------------------------
    store.disconnect();
    expect(store.getState().connection).not.toBe("live");
    await store.connect();
    expect(store.getState().connection).toBe("live");
    expect(store.getState().attentionCardsById[signoff.card_id]).toBeDefined();
    expect(store.getState().projectsById[projectId]?.current_stage).toBe("accept");
    store.disconnect();
  }, 180_000);
});

/**
 * Drive a second requirement of the same project to its own open `stage2_spec_gate` card.
 *
 * It exists for the ranking assertion: one open card cannot show an order. The events are the
 * Worker's, uploaded through the same bearer route, so the Hub opens this gate exactly as it opens the
 * first one — no fixture and no direct row write.
 */
async function openSecondRequirement(): Promise<string> {
  const briefId = "brief-console-02";
  const head = "3".repeat(40);
  const created = await client.createBrief(projectId, {
    head_commit_sha: head,
    brief: {
      project_id: projectId,
      brief_id: briefId,
      title: "the second requirement",
      goal: "give the inbox two cards to rank",
      target_modules: ["<REPO_ROOT>/crates/beta"],
      constraints: ["stay inside owned_paths"],
      fast_track: true,
      created_at_ms: 1_732_000_000_000,
    },
  });
  expect(created.brief.brief_id).toBe(briefId);
  expectStatus(
    await uploadEvents([
      {
        type: "stage2_explore_completed",
        data: {
          brief_id: briefId,
          proposal_round: 1,
          repo_facts: {
            brief_id: briefId,
            head_commit_sha: head,
            public_contracts: [],
            constraints_and_debt: [],
          },
          worker_proposal: proposalBody(),
        },
      },
    ]),
  );
  expectStatus(
    await uploadEvents([
      {
        type: "stage2_compare_completed",
        data: { brief_id: briefId, proposal_round: 1, report: comparisonReport(head, briefId) },
      },
    ]),
  );
  return briefId;
}

/** Assert an upload was accepted, quoting the Hub's error body when it was not. */
async function expectStatus(response: Response, expected = 200): Promise<void> {
  if (response.status === expected) return;
  throw new Error(
    `worker upload answered ${response.status}: ${await response.text().catch(() => "<no body>")}`,
  );
}

/** Wait for a card of `kind` to reach the store. */
async function waitForCard(store: SseStore, kind: string) {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    const card = selectOpenCards(store.getState()).find((candidate) => candidate.kind === kind);
    if (card) return card;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(
    `card ${kind} never reached the store; kinds=${JSON.stringify(
      selectOpenCards(store.getState()).map((card) => card.kind),
    )}`,
  );
}

/** Wait until `check` holds. */
async function waitFor(check: () => boolean, what: string): Promise<void> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (check()) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`timed out waiting for ${what}`);
}
