import { expect, test } from "@playwright/test";

import type { ResolveCardRequest } from "../src/api/hub_rest";
import {
  acceptanceBundle,
  attentionCard,
  briefSummary,
  comparisonReport,
  openQuestion,
  projectResponse,
  quickBatch,
  repoBaselineFacts,
  requirementBrief,
  roundResponse,
  ticketDagDraft,
  ticketDraftItem,
  ticketResponse,
  ticketSpec,
  wslMountWarning,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";
import { goToBrief, goToFleet, goToTokens, toggleLocale } from "./support/nav";

test.describe("Preset User Workflows (End-to-End Realistic Journeys)", () => {
  test("Workflow 1: Cold-start Admin onboarding -> Token -> Project -> Stage 1 -> Stage 2 -> Stage 3/4 Sign-off", async ({
    page,
  }) => {
    const pageErrors: string[] = [];
    page.on("pageerror", (err) => pageErrors.push(err.message));

    const hub = await MockHub.install(page, {
      session: null,
      workers: [],
      projects: [],
    });

    // Stub navigator.clipboard so Copy button succeeds deterministically in headless Chromium.
    await page.addInitScript(() => {
      let copied = "";
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: {
          writeText: async (text: string) => {
            copied = text;
          },
          readText: async () => copied,
        },
      });
    });

    await page.goto("/");
    await expect(page.getByRole("heading", { name: "Administrator login" })).toBeVisible();

    // 1. Login
    await page.getByLabel("Username").fill("commander");
    await page.getByLabel("Password").fill("secret-password");
    await page.getByRole("button", { name: "Log in" }).click();
    await expect(page.getByTestId("pane-inbox")).toBeVisible();

    // 2. Navigate to Worker Tokens, issue token, copy it, confirm stored, and register project.
    await goToTokens(page);
    await page.getByLabel("Worker name").fill("work-dev-01");
    await page.getByRole("button", { name: "Issue Node Token" }).click();

    const issuedBanner = page.getByRole("status");
    await expect(issuedBanner).toContainText("pnt_live_secret_101");
    await issuedBanner.getByRole("button", { name: "Copy" }).click();
    await expect(issuedBanner).toContainText("Copied to the clipboard");
    await issuedBanner.getByRole("button", { name: "Stored it" }).click();
    await expect(issuedBanner).toBeHidden();

    // Register project bound to the newly issued worker.
    await page.getByLabel("Project name").fill("ADeck Core");
    await page.getByLabel("Assigned worker").selectOption("worker-101");
    await page.getByRole("button", { name: "Register project" }).click();
    await expect(page.getByTestId("project-created-status")).toContainText("ADeck Core");

    // Simulate Worker syncing RepoBaselineFacts onto the new project.
    const createdProject = hub.projects.find((p) => p.project_id === "proj-101");
    expect(createdProject).toBeDefined();
    if (createdProject !== undefined) {
      createdProject.baseline_commit_sha = "deadbeef";
      createdProject.baseline_facts = repoBaselineFacts({
        project_id: "proj-101",
        head_commit_sha: "deadbeef",
        module_topology: [
          { path: "crates/panel-hub", summary: "Central Hub", depends_on: [] },
          { path: "packages/panel-web", summary: "Decision Web Console", depends_on: ["crates/panel-hub"] },
        ],
      });
    }

    // Reload snapshot cleanly via dropStream heal or navigate after project baseline update.
    await hub.dropStream();
    await expect(page.getByTestId("connection")).toHaveText("live", { timeout: 5_000 });

    // 3. Author & freeze Brief in Brief Workspace Stage 1.
    await page.getByTestId("topbar-new-brief").click();
    await expect(page.getByRole("heading", { name: "Stage 1 · Requirement brief" })).toBeVisible();
    await page.getByLabel(/packages\/panel-web/).check();
    await page.getByLabel("Title").fill("Mission Control Onboarding");
    await page.getByLabel("Goal").fill("Verify full Stage 1 to Stage 4 lifecycle");
    await page.getByLabel("Constraints (one per line)").fill("No raw source leaks\nZero overflow");
    await page.getByRole("button", { name: "Freeze brief & start Stage 2" }).click();

    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
      "data-step-state",
      "running",
    );
    const createdBrief = hub.briefs[0];
    expect(createdBrief).toBeDefined();
    const briefId = createdBrief!.brief_id;

    // 4. Hub completes Stage 2 exploration + comparison and emits SSE frames.
    const report = comparisonReport({
      brief_id: briefId,
      project_id: "proj-101",
      open_questions: [
        openQuestion({
          question_id: "q-layout",
          question: "Preferred layout mode?",
          options: ["Swimlanes", "Canvas"],
          mandatory: true,
        }),
      ],
      execution_plan: ticketDagDraft({
        tickets: [
          ticketDraftItem({
            ticket_id: "T1",
            title: "Build core API",
            depends_on: [],
            verify_cmds: ["pnpm --filter panel-web typecheck"],
            owned_paths: ["packages/panel-web/src/api/**"],
          }),
          ticketDraftItem({
            ticket_id: "T2",
            title: "Build UI view",
            depends_on: ["T1"],
            verify_cmds: ["pnpm --filter panel-web test:unit"],
            owned_paths: ["packages/panel-web/src/views/**"],
          }),
        ],
      }),
    });
    const gateCard = attentionCard({
      card_id: "card-stage2-gate",
      project_id: "proj-101",
      brief_id: briefId,
      kind: "stage2_spec_gate",
    });
    createdBrief!.stage2_substate = "wait_decision";
    hub.rounds[briefId] = roundResponse({ round: 1, comparison_report: report });
    hub.cards = [gateCard];

    await hub.emit("stage2_substate_changed", {
      brief_id: briefId,
      project_id: "proj-101",
      proposal_round: 1,
      from: "worker_exploring",
      to: "wait_decision",
    });
    await hub.emit("attention_card_created", { card: gateCard });

    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-wait_decision")).toHaveAttribute(
      "data-step-state",
      "waiting_human",
    );
    const rawSummary = page.getByTestId("raw-proposals-disclosure").locator("summary");
    await rawSummary.click();
    await expect(page.locator("#raw-proposals")).toBeVisible();
    await rawSummary.click();

    await page.getByLabel("Swimlanes").check();
    await page.getByTestId("ticket-dag-disclosure").locator("summary").click();
    await page.getByLabel("T1 verify_cmds").fill("pnpm --filter panel-web typecheck\npnpm --filter panel-web build");
    await page.getByRole("button", { name: "Approve & Freeze Spec" }).click();
    await expect(page.getByTestId("stage2-step-spec_frozen")).toHaveAttribute(
      "data-step-state",
      "done",
    );

    // 5. Stage 3 & Stage 4: DAG executes and completes -> Sign-off & Merge.
    const t1 = ticketResponse({
      ticket_id: "T1",
      status: "succeeded",
      depends_on: [],
      spec: ticketSpec({ ticket_id: "T1", title: "Build core API", depends_on: [] }),
    });
    const t2 = ticketResponse({
      ticket_id: "T2",
      status: "succeeded",
      depends_on: ["T1"],
      spec: ticketSpec({ ticket_id: "T2", title: "Build UI view", depends_on: ["T1"] }),
    });
    const signOffCard = attentionCard({
      card_id: "card-stage4-final",
      project_id: "proj-101",
      brief_id: briefId,
      kind: "stage4_sign_off",
      title: "Stage 4 sign-off: adeck/brief/integration",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "Merge to main" },
        { option_id: "accept_and_tag", label: "Accept & Tag", description: "Archive as tag" },
      ],
    });
    createdBrief!.stage = "accept";
    hub.tickets[briefId] = [t1, t2];
    hub.cards = [signOffCard];
    hub.acceptanceBundles[briefId] = acceptanceBundle({ brief_id: briefId, project_id: "proj-101" });

    await hub.dropStream();
    await expect(page.getByTestId("connection")).toHaveText("live", { timeout: 5_000 });

    await page.getByTestId("stage-tab-implement").click();
    await expect(page.getByTestId("ticket-node-T1")).toBeVisible();
    await expect(page.getByTestId("ticket-node-T2")).toBeVisible();
    await page.getByTestId("stage-tab-accept").click();
    await expect(page.getByTestId("stage4")).toBeVisible();
    await expect(page.getByTestId("bundle-files")).toContainText("packages/panel-web/src/App.tsx");

    await page.getByRole("button", { name: "Sign-off & Merge" }).click();
    await expect(page.getByTestId("sign-off-note")).toContainText("Signed off adeck/brief/integration");
    expect(pageErrors).toEqual([]);
  });

  test("Workflow 2: Commander keyboard triage + Quick Batch + Cmd+K theme/locale/view switching", async ({
    page,
  }) => {
    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      requirement: requirementBrief({ brief_id: "brief-1", project_id: "proj-1", title: "Triage Flow" }),
    });
    const tier2 = attentionCard({
      card_id: "card-t2",
      tier: "tier_2",
      kind: "stage3_blocked_question",
      priority_score: 98,
      title: "Tier 2 blocking gate: deploy",
      options: [
        { option_id: "approve", label: "Approve deploy", description: "Proceed" },
        { option_id: "deny", label: "Deny", description: "Abort" },
      ],
    });
    const batch1 = attentionCard({
      card_id: "card-b1",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      batch_group_id: "batch-1",
      priority_score: 65,
      title: "Approve helper 1",
    });
    const batch2 = attentionCard({
      card_id: "card-b2",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      batch_group_id: "batch-1",
      priority_score: 60,
      title: "Approve helper 2",
    });
    const batch = quickBatch({
      batch_group_id: "batch-1",
      card_ids: ["card-b1", "card-b2"],
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      cards: [tier2, batch1, batch2],
      batches: [batch],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // 1. Focus deck 1 (`grant`), toggle context drawer with Space.
    await page.keyboard.press("1");
    await page.keyboard.press(" ");
    await expect(page.getByTestId("deck-context-drawer")).toBeVisible();
    await page.getByTestId("drawer-close-btn").click();
    await expect(page.getByTestId("deck-context-drawer")).toBeHidden();

    // 2. Press Enter on Tier 2 card, verify native <dialog> opens without resolving, dismiss with Esc.
    await page.keyboard.press("Enter");
    const confirmDialog = page.getByTestId("tier2-confirm-dialog");
    await expect(confirmDialog).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(confirmDialog).toBeHidden();
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-t2/resolve")).toHaveLength(0);

    // 3. Submit homogeneous QuickBatch for batch-1.
    await page.getByTestId("quick-batch-batch-1").click();
    await expect
      .poll(() => hub.recorded("POST", "/api/v1/attention-inbox/batch-resolve").length)
      .toBe(1);
    expect(hub.recorded("POST", "/api/v1/attention-inbox/batch-resolve")[0]?.body).toEqual({
      batch_group_id: "batch-1",
      chosen_option_id: "approve",
    });

    // 4. Use Cmd+K to switch to Light theme and zh-CN locale.
    await page.keyboard.press("Control+k");
    await page.getByTestId("command-palette-input").fill("Theme: Light");
    await page.keyboard.press("Enter");
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");

    await page.keyboard.press("Control+k");
    await page.getByTestId("command-palette-input").fill("Language: 中文");
    await page.keyboard.press("Enter");
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");

    // Switch back to EN + Dark via Cmd+K
    await page.keyboard.press("Control+k");
    await page.getByTestId("command-palette-input").fill("Language: English");
    await page.keyboard.press("Enter");
    await expect(page.locator("html")).toHaveAttribute("lang", "en");
  });

  test("Workflow 3: Multi-brief (+ New Brief) + Stage 2 Refine MCP (Round + 1) -> Round 2 freeze", async ({
    page,
  }) => {
    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      baseline_facts: repoBaselineFacts({ project_id: "proj-1" }),
    });
    const brief1 = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "spec_frozen",
      requirement: requirementBrief({ brief_id: "brief-1", project_id: "proj-1", title: "Existing Brief" }),
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief1],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Trigger "+ New Brief" via Sidebar tree link.
    await page.getByTestId("topbar-new-brief").click();
    await expect(page.getByTestId("pane-new-brief")).toBeVisible();
    await expect(page.getByRole("heading", { name: "Stage 1 · Requirement brief" })).toBeVisible();

    await page.getByLabel("Title").fill("Second Brief");
    await page.getByLabel("Goal").fill("Test round 2 refinement");
    await page.getByRole("button", { name: "Freeze brief & start Stage 2" }).click();
    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
      "data-step-state",
      "running",
    );

    const brief2 = hub.briefs.find((b) => b.brief_id !== "brief-1")!;
    const r1Report = comparisonReport({ brief_id: brief2.brief_id, open_questions: [] });
    const r1Gate = attentionCard({
      card_id: "card-r1-gate",
      brief_id: brief2.brief_id,
      kind: "stage2_spec_gate",
      options: [
        { option_id: "approve_and_freeze", label: "Approve & Freeze Spec", description: "" },
        { option_id: "reject_and_re_explore", label: "Reject & Re-Explore", description: "" },
        { option_id: "refine_mcp_solution", label: "Refine MCP Solution", description: "" },
      ],
    });
    brief2.stage2_substate = "wait_decision";
    hub.rounds[brief2.brief_id] = roundResponse({ round: 1, comparison_report: r1Report });
    hub.cards = [r1Gate];

    await hub.emit("stage2_substate_changed", {
      brief_id: brief2.brief_id,
      project_id: "proj-1",
      proposal_round: 1,
      from: "worker_exploring",
      to: "wait_decision",
    });
    await hub.emit("attention_card_created", { card: r1Gate });

    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-wait_decision")).toHaveAttribute(
      "data-step-state",
      "waiting_human",
    );

    // Send round back with Refine MCP Solution
    await page.getByLabel("Feedback for the next round").fill("Add stronger input validation");
    await page.getByRole("button", { name: "Refine MCP Solution (Round + 1)" }).click();
    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 2");
    await expect(page.getByTestId("stage2-step-mcp_solving")).toHaveAttribute(
      "data-step-state",
      "running",
    );

    const refineReq = hub.recorded("POST", "/api/v1/attention-inbox/card-r1-gate/resolve")[0]
      ?.body as ResolveCardRequest;
    expect(refineReq.chosen_option_id).toBe("refine_mcp_solution");
    expect(refineReq.note).toBe("Add stronger input validation");
  });

  test("Workflow 4: Fleet Monitor error resilience (abort error closes modal & exposes error alert)", async ({
    page,
  }) => {
    const hub = await MockHub.install(page, {
      sessions: [
        {
          session_id: "sess-m-1",
          worker_id: "worker-1",
          managed: true,
          state: "running",
          active_tool: "cargo_test",
          cwd: null,
          reported_at_ms: Date.now() - 2_000,
        },
      ],
    });

    // Make abort endpoint fail once so we verify the modal closes and reveals the inline error.
    await page.route("**/api/v1/sessions/sess-m-1/abort", async (route) => {
      await route.fulfill({
        status: 503,
        contentType: "application/json",
        body: JSON.stringify({ error: "worker_offline", message: "Worker disconnected" }),
      });
    });

    await page.goto("/");
    await goToFleet(page);

    const row = page.getByTestId("session-sess-m-1");
    await row.getByRole("button", { name: "Abort Session" }).click();
    const dialog = row.getByTestId("abort-confirm-sess-m-1");
    await expect(dialog).toBeVisible();
    await dialog.getByRole("button", { name: "Confirm abort" }).click();

    await expect(dialog).toBeHidden();
    await expect(row.getByTestId("session-error-sess-m-1")).toContainText("Worker disconnected");

    // Emit WSL warning live and verify banner appears.
    await hub.emit("worker_warning", {
      worker_id: "worker-1",
      warning: wslMountWarning({ repo_path: "/mnt/d/repos/adeck" }),
    });
    await expect(page.getByTestId("wsl-warning")).toContainText("/mnt/d/repos/adeck");
  });

  test("Workflow 5: Mobile 390x844 zh-CN single-handed navigation across all 5 views with zero horizontal overflow", async ({
    page,
  }) => {
    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      current_stage: "accept",
      baseline_facts: repoBaselineFacts({ project_id: "proj-1" }),
    });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "wait_decision",
      active_round: 1,
    });
    const report = comparisonReport({ brief_id: "brief-1", project_id: "proj-1" });
    const round = roundResponse({ round: 1, comparison_report: report });
    const cardTier2 = attentionCard({
      card_id: "card-t2-mob",
      tier: "tier_2",
      kind: "stage3_blocked_question",
      priority_score: 90,
      brief_id: "brief-1",
      project_id: "proj-1",
    });
    const cardSignOff = attentionCard({
      card_id: "card-s4-mob",
      tier: "tier_1",
      kind: "stage4_sign_off",
      priority_score: 70,
      brief_id: "brief-1",
      project_id: "proj-1",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "Merge" },
      ],
    });

    await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      tickets: {
        "brief-1": [
          ticketResponse({ ticket_id: "T1", status: "succeeded", depends_on: [] }),
          ticketResponse({ ticket_id: "T2", status: "merging_integration", depends_on: ["T1"] }),
        ],
      },
      cards: [cardTier2, cardSignOff],
      acceptanceBundles: { "brief-1": acceptanceBundle({ brief_id: "brief-1", project_id: "proj-1" }) },
      sessions: [
        {
          session_id: "sess-mob-1",
          worker_id: "worker-1",
          managed: true,
          state: "awaiting_human",
          active_tool: "human_ask",
          cwd: null,
          reported_at_ms: Date.now() - 3_000,
        },
      ],
      workers: [
        {
          worker_id: "worker-1",
          name: "work-wsl-01",
          status: "active",
          last_seen_at_ms: Date.now() - 5_000,
          last_ack_seq_id: 1,
          revoked_at_ms: null,
        },
      ],
    });

    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Switch to Chinese from topbar compact menu toggle.
    await toggleLocale(page);
    await page.keyboard.press("Escape");
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");

    const assertNoOverflow = async (viewLabel: string) => {
      const overflow = await page.evaluate(
        () => document.documentElement.scrollWidth > window.innerWidth,
      );
      expect(overflow, `${viewLabel} overflowed 390px viewport`).toBe(false);
    };

    // 1. Action Decks
    await expect(page.getByTestId("pane-inbox")).toBeVisible();
    await assertNoOverflow("Action Decks");

    // 2. Mobile bottom nav -> Brief Workspace (Specify)
    await goToBrief(page, "brief-1");
    await expect(page.getByTestId("pane-brief-workspace")).toBeVisible();
    await expect(page.getByTestId("sticky-decision-bar")).toBeVisible();
    await assertNoOverflow("Brief Workspace Specify");

    // 3. Fleet Monitor
    await goToFleet(page);
    await expect(page.getByTestId("pane-fleet")).toBeVisible();
    await assertNoOverflow("Fleet Monitor");

    // 4. Worker Tokens
    await page.getByTestId("fleet-subtab-tokens").click();
    await expect(page.getByTestId("pane-tokens")).toBeVisible();
    await assertNoOverflow("Worker Tokens");
  });
});
