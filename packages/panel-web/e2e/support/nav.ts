import type { Page } from "@playwright/test";

/** Open the compact topbar settings menu (`...`) if not already open. */
export async function openTopbarMenu(page: Page): Promise<void> {
  const popover = page.getByTestId("topbar-menu-popover");
  if (!(await popover.isVisible())) {
    await page.getByTestId("topbar-menu-trigger").click();
    await popover.waitFor({ state: "visible" });
  }
}

/** Navigate to Worker Tokens via the topbar compact menu. */
export async function goToTokens(page: Page): Promise<void> {
  await openTopbarMenu(page);
  await page.getByTestId("menu-open-tokens").click();
}

function isMobileViewport(page: Page): boolean {
  const size = page.viewportSize();
  return size !== null && size.width < 768;
}

/** Navigate to Fleet Monitor via topbar segmented nav (desktop) or bottom nav (mobile). */
export async function goToFleet(page: Page): Promise<void> {
  await page.getByTestId(isMobileViewport(page) ? "mobile-nav-fleet" : "nav-seg-fleet").click();
}

/** Navigate to Action Decks (Inbox) via topbar segmented nav (desktop) or bottom nav (mobile). */
export async function goToDecks(page: Page): Promise<void> {
  await page.getByTestId(isMobileViewport(page) ? "mobile-nav-decks" : "nav-seg-decks").click();
}

/** Navigate to a specific brief stage inside BriefWorkspace using the topbar switcher. */
export async function goToBrief(page: Page, briefId: string): Promise<void> {
  await page.getByTestId("connection").waitFor({ state: "attached" });
  await page.waitForFunction(
    () => {
      const el = document.querySelector('[data-testid="connection"]');
      return el !== null && el.textContent?.trim() !== "";
    },
    undefined,
    { timeout: 10_000 },
  );
  await page
    .getByTestId(isMobileViewport(page) ? "mobile-nav-workspace" : "nav-seg-workspace")
    .click();
  const switcher = page.getByTestId("workspace-brief-switcher");
  await switcher.waitFor({ state: "visible" });
  const optionValue = await switcher.evaluate((el, id) => {
    const select = el as HTMLSelectElement;
    for (const opt of Array.from(select.options)) {
      if (opt.value.endsWith(`:${id}`)) return opt.value;
    }
    return null;
  }, briefId);
  if (optionValue !== null) {
    await switcher.selectOption(optionValue);
  }
}

/** Log out via the topbar compact menu. */
export async function logOut(page: Page): Promise<void> {
  await openTopbarMenu(page);
  await page.getByTestId("menu-logout").click();
}

/** Switch theme (`dark` | `light` | `system`) via the topbar compact menu. */
export async function selectTheme(page: Page, label: "Dark" | "Light" | "System"): Promise<void> {
  await openTopbarMenu(page);
  await page.getByTestId("topbar-menu-popover").getByRole("button", { name: label, exact: true }).click();
}

/** Toggle locale (EN/中文) via the topbar compact menu. */
export async function toggleLocale(page: Page): Promise<void> {
  await openTopbarMenu(page);
  await page.getByTestId("topbar-menu-popover").getByRole("button", { name: /switch language|切换语言/i }).click();
}
