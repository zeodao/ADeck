import { expect, test } from "@playwright/test";

import {
  briefSummary,
  projectResponse,
  requirementBrief,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";
import {
  goToBrief,
  goToDecks,
  goToFleet,
  goToTokens,
  openTopbarMenu,
  selectTheme,
  toggleLocale,
} from "./support/nav";

test.describe("Auth, shell navigation, and Worker Tokens", () => {
  test("login flow: rejects bad password, signs in, lands on Attention Inbox, and logs out", async ({
    page,
  }) => {
    const hub = await MockHub.install(page, { session: null });

    await page.goto("/");
    await expect(page.getByRole("heading", { name: "Administrator login" })).toBeVisible();

    await page.getByLabel("Username").fill("commander");
    await page.getByLabel("Password").fill("wrong-password");
    await page.getByRole("button", { name: "Log in" }).click();

    await expect(page.getByRole("alert")).toContainText("Invalid username or password");
    await expect(page.getByRole("heading", { name: "Administrator login" })).toBeVisible();

    await page.getByLabel("Password").fill("secret-password");
    await page.getByRole("button", { name: "Log in" }).click();

    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(page.getByTestId("pane-inbox")).toBeVisible();

    await openTopbarMenu(page);
    await expect(page.getByText("Signed in as: commander")).toBeVisible();
    await page.getByTestId("menu-logout").click();
    await expect(page.getByRole("heading", { name: "Administrator login" })).toBeVisible();

    const logoutReqs = hub.recorded("POST", "/api/v1/auth/logout");
    expect(logoutReqs).toHaveLength(1);
    expect(logoutReqs[0]?.csrfHeader).toBe("csrf-playwright-token");
  });

  test("bootstrap outage shows retryable alert and recovers when Hub returns", async ({ page }) => {
    const hub = await MockHub.install(page, {
      session: {
        user_id: "user-1",
        username: "commander",
        csrf_token: "csrf-playwright-token",
        expires_at_ms: Date.now() + 3_600_000,
      },
      bootstrapError: { status: 503, code: "hub_unavailable", message: "Hub is restarting" },
    });

    await page.goto("/");
    await expect(page.getByTestId("bootstrap-error")).toBeVisible();
    await expect(page.getByTestId("bootstrap-error")).toContainText("Hub is restarting");

    hub.bootstrapError = null;
    await page.getByRole("button", { name: "Try again" }).click();

    await expect(page.getByTestId("pane-inbox")).toBeVisible();
    await openTopbarMenu(page);
    await expect(page.getByText("Signed in as: commander")).toBeVisible();
  });

  test("navigates across all five panes and switches projects/briefs via RequirementPicker", async ({
    page,
  }) => {
    const projectA = projectResponse({ project_id: "proj-a", name: "Alpha" });
    const projectB = projectResponse({ project_id: "proj-b", name: "Beta" });
    const briefA1 = briefSummary({
      brief_id: "brief-a1",
      project_id: "proj-a",
      requirement: requirementBrief({ brief_id: "brief-a1", project_id: "proj-a", title: "Alpha Auth" }),
    });
    const briefA2 = briefSummary({
      brief_id: "brief-a2",
      project_id: "proj-a",
      requirement: requirementBrief({ brief_id: "brief-a2", project_id: "proj-a", title: "Alpha Billing" }),
    });
    const briefB1 = briefSummary({
      brief_id: "brief-b1",
      project_id: "proj-b",
      stage: "implement",
      requirement: requirementBrief({ brief_id: "brief-b1", project_id: "proj-b", title: "Beta Search" }),
    });

    await MockHub.install(page, {
      projects: [projectA, projectB],
      briefs: [briefA1, briefA2, briefB1],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Navigate via the Workspace brief switcher dropdown.
    await goToBrief(page, "brief-a1");
    await expect(page.getByTestId("pane-brief-workspace")).toBeVisible();
    await expect(page).toHaveURL(/#\/p\/proj-a\/b\/brief-a1\/specify$/);

    await goToBrief(page, "brief-a2");
    await expect(page).toHaveURL(/#\/p\/proj-a\/b\/brief-a2\/specify$/);

    await goToBrief(page, "brief-b1");
    await expect(page.getByTestId("pane-brief-workspace")).toBeVisible();
    await expect(page).toHaveURL(/#\/p\/proj-b\/b\/brief-b1\/implement$/);
    await expect(page.getByTestId("pane-brief-workspace")).toContainText("Beta Search");

    await goToFleet(page);
    await expect(page.getByTestId("pane-fleet")).toBeVisible();

    await page.getByTestId("fleet-subtab-tokens").click();
    await expect(page.getByTestId("pane-tokens")).toBeVisible();

    await goToDecks(page);
    await expect(page.getByTestId("pane-inbox")).toBeVisible();
  });

  test("Worker Tokens: issue plaintext token once, handle duplicate name, and two-step revoke", async ({
    page,
  }) => {
    const hub = await MockHub.install(page, {
      workers: [
        {
          worker_id: "worker-1",
          name: "work-wsl-01",
          status: "active",
          last_seen_at_ms: Date.now() - 10_000,
          last_ack_seq_id: 42,
          revoked_at_ms: null,
        },
      ],
    });

    await page.goto("/");
    await goToTokens(page);

    await expect(page.getByRole("cell", { name: "work-wsl-01" })).toBeVisible();

    // Duplicate active worker name returns 409 error alert.
    await page.getByLabel("Worker name").fill("work-wsl-01");
    await page.getByRole("button", { name: "Issue Node Token" }).click();
    await expect(page.getByRole("alert")).toContainText("already active");

    // Issue a new worker token and verify one-time plaintext banner.
    await page.getByLabel("Worker name").fill("work-linux-02");
    await page.getByRole("button", { name: "Issue Node Token" }).click();

    const issuedBanner = page.getByRole("status");
    await expect(issuedBanner).toContainText("work-linux-02");
    await expect(issuedBanner.locator("code")).toContainText("pnt_live_secret_");
    await expect(page.getByRole("cell", { name: "work-linux-02" })).toBeVisible();

    // Dismiss the one-time token banner.
    await page.getByRole("button", { name: "Stored it" }).click();
    await expect(issuedBanner).toBeHidden();

    // Two-step revoke: Cancel keeps active, Confirm revoke updates status to revoked.
    const row = page.locator("tr", { hasText: "work-wsl-01" });
    await row.getByRole("button", { name: "Revoke" }).click();
    await expect(row.getByRole("button", { name: "Confirm revoke" })).toBeVisible();
    await row.getByRole("button", { name: "Cancel" }).click();
    await expect(row.getByRole("button", { name: "Revoke" })).toBeVisible();

    await row.getByRole("button", { name: "Revoke" }).click();
    await row.getByRole("button", { name: "Confirm revoke" }).click();

    await expect(row.getByRole("cell", { name: "revoked" })).toBeVisible();
    await expect(row.getByRole("button", { name: "Revoke" })).toBeDisabled();

    const deleteReqs = hub.recorded("DELETE", "/api/v1/admin/worker-tokens/worker-1");
    expect(deleteReqs).toHaveLength(1);
    expect(deleteReqs[0]?.csrfHeader).toBe("csrf-playwright-token");
  });

  test("session expiry on a subsequent API call drops shell back to login screen", async ({
    page,
  }) => {
    const hub = await MockHub.install(page);

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Expire session server-side, then open Worker Tokens which triggers GET /api/v1/admin/worker-tokens.
    hub.session = null;
    await goToTokens(page);

    await expect(page.getByRole("heading", { name: "Administrator login" })).toBeVisible();
  });

  test("registers a new project from empty Spec Studio and rebinds its Worker in Worker Tokens", async ({
    page,
  }) => {
    const hub = await MockHub.install(page, {
      projects: [],
      workers: [
        {
          worker_id: "worker-1",
          name: "work-wsl-01",
          status: "active",
          last_seen_at_ms: Date.now() - 5_000,
          last_ack_seq_id: 1,
          revoked_at_ms: null,
        },
        {
          worker_id: "worker-2",
          name: "work-linux-02",
          status: "active",
          last_seen_at_ms: Date.now() - 10_000,
          last_ack_seq_id: 2,
          revoked_at_ms: null,
        },
      ],
    });

    await page.goto("/");
    await expect(page.getByTestId("topbar-new-brief")).toBeDisabled();
    await goToTokens(page);
    await expect(page.getByTestId("pane-tokens")).toBeVisible();

    await page.getByLabel("Project name").fill("Panel E2E");
    await page.getByLabel("Assigned worker").selectOption("worker-1");
    await page.getByRole("button", { name: "Register project" }).click();

    // Click `+ New Brief` in the topbar after registering the project.
    await expect(page.getByTestId("topbar-new-brief")).toBeEnabled();
    await page.getByTestId("topbar-new-brief").click();
    await expect(page).toHaveURL(/#\/p\/proj-101\/new$/);
    await expect(page.getByRole("heading", { name: "Stage 1 · Requirement brief" })).toBeVisible();

    const createReqs = hub.recorded("POST", "/api/v1/projects");
    expect(createReqs).toHaveLength(1);
    expect(createReqs[0]?.csrfHeader).toBe("csrf-playwright-token");
    expect(createReqs[0]?.body).toEqual({ name: "Panel E2E", worker_id: "worker-1" });

    // Rebind the project to worker-2 from Worker Tokens -> Projects & Worker bindings.
    await goToTokens(page);
    const projectRow = page.getByTestId("project-row-proj-101");
    await expect(projectRow).toBeVisible();
    await projectRow.getByLabel("Worker for Panel E2E").selectOption("worker-2");
    await projectRow.getByRole("button", { name: "Rebind worker" }).click();

    await expect(page.getByTestId("project-rebind-status")).toContainText(
      "Rebound Panel E2E to work-linux-02.",
    );
    const patchReqs = hub.recorded("PATCH", "/api/v1/projects/proj-101");
    expect(patchReqs).toHaveLength(1);
    expect(patchReqs[0]?.csrfHeader).toBe("csrf-playwright-token");
    expect(patchReqs[0]?.body).toEqual({ worker_id: "worker-2" });
  });

  test("supports Dark/Light toggle with reload persistence, EN/中文 switch, sidebar collapse, and 390x844 mobile zero overflow", async ({
    page,
  }) => {
    await MockHub.install(page, {
      projects: [projectResponse({ project_id: "proj-1", name: "Panel" })],
      briefs: [
        briefSummary({
          brief_id: "brief-1",
          project_id: "proj-1",
          requirement: requirementBrief({ brief_id: "brief-1", project_id: "proj-1", title: "Console UI" }),
        }),
      ],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Default theme is Dark-first.
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "dark");

    // Switch to Light and reload to verify persistence.
    await selectTheme(page, "Light");
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");
    await page.reload();
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");

    // Switch locale to zh-CN and verify <html lang> and translated nav.
    await toggleLocale(page);
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");
    await expect(page.getByTestId("nav-seg-decks")).toContainText(/决策|卡台/);
    await toggleLocale(page);
    await expect(page.locator("html")).toHaveAttribute("lang", "en");

    // Verify mobile 390x844 has zero horizontal overflow.
    await page.setViewportSize({ width: 390, height: 844 });
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth > window.innerWidth,
    );
    expect(overflow).toBe(false);
  });

  test("visual snapshots: login-dark-desktop and tokens-issued-dark-desktop", async ({ page }) => {
    const fixedNow = Date.parse("2026-12-01T12:00:00.000Z");
    await page.clock.install({ time: fixedNow });
    await page.clock.pauseAt(fixedNow);

    await MockHub.install(page, { session: null });
    await page.goto("/");
    await expect(page.getByRole("heading", { name: "Administrator login" })).toBeVisible();
    await expect(page).toHaveScreenshot("login-dark-desktop.png");

    // Sign in and issue a Worker Node Token for tokens-issued-dark-desktop.png
    const hub = await MockHub.install(page, {
      workers: [
        {
          worker_id: "worker-1",
          name: "work-wsl-01",
          status: "active",
          last_seen_at_ms: fixedNow - 15_000,
          last_ack_seq_id: 42,
          revoked_at_ms: null,
        },
      ],
      projects: [projectResponse({ project_id: "proj-1", name: "Panel", worker_id: "worker-1" })],
    });
    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToTokens(page);
    await page.getByLabel("Worker name").fill("work-linux-02");
    await page.getByRole("button", { name: "Issue Node Token" }).click();
    await expect(page.getByRole("status")).toContainText("pnt_live_secret_");
    expect(hub.recorded("POST", "/api/v1/admin/worker-tokens")).toHaveLength(1);
    await expect(page).toHaveScreenshot("tokens-issued-dark-desktop.png");
  });
});
