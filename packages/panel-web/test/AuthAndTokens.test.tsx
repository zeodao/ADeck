/**
 * The Auth/Tokens seam: `docs/specs/m5-panel-web.md` ticket M5-T1's fourth acceptance criterion —
 * "`AuthAndTokens.tsx` supports administrator login, displays newly issued Worker `Node Token`
 * plaintext once with a copy action, lists active Workers with `last_seen_at_ms` status, and revokes
 * a Worker token upon confirmation".
 *
 * The view is driven the way a Commander drives it: type into the forms, click the buttons, and
 * assert both the DOM and the requests `panel-hub` actually received.
 */
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test, vi } from "vitest";

import { CSRF_HEADER, PanelClient } from "../src/api/client";
import type {
  LoginResponse,
  ProjectResponse,
  SessionResponse,
  WorkerTokenSummary,
} from "../src/api/hub_rest";
import { formatLastSeen } from "../src/lib/format";
import { AuthAndTokens, ProjectRegistrationPanel } from "../src/views/AuthAndTokens";
import { projectResponse } from "./support/fixtures";
import { MockHub } from "./support/mock_transport";

afterEach(() => {
  vi.useRealTimers();
  cleanup();
});

const LOGIN_PATH = "/api/v1/auth/login";
const TOKENS_PATH = "/api/v1/admin/worker-tokens";
const PROJECTS_PATH = "/api/v1/projects";

/** The session a login hands back. */
const SESSION: SessionResponse = {
  user_id: "user-1",
  username: "commander",
  csrf_token: "csrf-1",
  expires_at_ms: 1_700_000_000_000,
};

/** One live Worker, seen 20 s before `NOW`. */
const NOW = 1_700_000_100_000;

function worker(overrides: Partial<WorkerTokenSummary> = {}): WorkerTokenSummary {
  return {
    worker_id: "worker-1",
    name: "work-wsl-01",
    last_seen_at_ms: NOW - 20_000,
    last_ack_seq_id: 12,
    status: "active",
    revoked_at_ms: null,
    ...overrides,
  };
}

/** A Hub with one live Worker and a working token endpoint set. */
function scriptedHub(workers: WorkerTokenSummary[] = [worker()]): MockHub {
  return new MockHub()
    .reply("POST", LOGIN_PATH, { ...SESSION, csrf_token: "csrf-1" } satisfies LoginResponse)
    .reply("GET", TOKENS_PATH, { workers })
    .reply(
      "POST",
      TOKENS_PATH,
      {
        worker_id: "worker-2",
        name: "work-wsl-02",
        node_token: "pnl_node_plaintext_once",
        issued_at_ms: NOW,
      },
      201,
    )
    .reply("DELETE", `${TOKENS_PATH}/worker-1`, { worker_id: "worker-1", revoked_at_ms: NOW });
}

/** A clipboard that records what the console asked it to copy. */
function recordingClipboard(): { writeText: (text: string) => Promise<void>; copied: string[] } {
  const copied: string[] = [];
  return {
    copied,
    writeText: async (text: string) => {
      copied.push(text);
    },
  };
}

/** Render the login screen. */
function renderLogin(hub: MockHub = scriptedHub()): {
  hub: MockHub;
  onSessionChange: ReturnType<typeof vi.fn>;
  client: PanelClient;
} {
  const client = new PanelClient({ fetch: hub.fetch });
  const onSessionChange = vi.fn();
  render(
    <AuthAndTokens
      client={client}
      session={null}
      onSessionChange={onSessionChange}
      now={() => NOW}
    />,
  );
  return { hub, onSessionChange, client };
}

/** Render the signed-in token console. */
function renderConsole(
  hub: MockHub = scriptedHub(),
  clipboard = recordingClipboard(),
): {
  hub: MockHub;
  client: PanelClient;
  clipboard: ReturnType<typeof recordingClipboard>;
  onSessionChange: ReturnType<typeof vi.fn>;
} {
  const client = new PanelClient({ fetch: hub.fetch });
  client.setCsrfToken(SESSION.csrf_token);
  const onSessionChange = vi.fn();
  render(
    <AuthAndTokens
      client={client}
      session={SESSION}
      onSessionChange={onSessionChange}
      clipboard={clipboard}
      now={() => NOW}
    />,
  );
  return { hub, client, clipboard, onSessionChange };
}

describe("AuthAndTokens", () => {
  describe("administrator login", () => {
    test("the login form posts credentials and hands the session to the shell", async () => {
      const user = userEvent.setup();
      const { hub, onSessionChange } = renderLogin();

      await user.type(screen.getByLabelText(/username/i), "commander");
      await user.type(screen.getByLabelText(/password/i), "correct horse");
      await user.click(screen.getByRole("button", { name: /log in/i }));

      await waitFor(() => expect(onSessionChange).toHaveBeenCalledTimes(1));
      expect(onSessionChange).toHaveBeenCalledWith(
        expect.objectContaining({ username: "commander", csrf_token: "csrf-1" }),
      );
      const [request] = hub.requestsTo("POST", LOGIN_PATH);
      expect(request?.body).toEqual({ username: "commander", password: "correct horse" });
      expect(request?.credentials).toBe("same-origin");
      // Nothing to protect yet: the CSRF token does not exist until this call answers.
      expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBeUndefined();
    });

    test("a rejected login shows the Hub's reason and keeps the shell signed out", async () => {
      const user = userEvent.setup();
      const hub = scriptedHub().fail(
        "POST",
        LOGIN_PATH,
        401,
        "invalid_credentials",
        "username or password is incorrect",
      );
      const { onSessionChange } = renderLogin(hub);

      await user.type(screen.getByLabelText(/username/i), "commander");
      await user.type(screen.getByLabelText(/password/i), "wrong");
      await user.click(screen.getByRole("button", { name: /log in/i }));

      expect(await screen.findByRole("alert")).toHaveTextContent(
        "username or password is incorrect",
      );
      expect(onSessionChange).not.toHaveBeenCalled();
      expect(screen.getByRole("button", { name: /log in/i })).toBeEnabled();
    });

    test("the submit button reports progress instead of accepting a double login", async () => {
      const user = userEvent.setup();
      const hub = scriptedHub();
      let release: (() => void) | undefined;
      const gate = new Promise<void>((resolve) => {
        release = resolve;
      });
      hub.route("POST", LOGIN_PATH, async () => {
        await gate;
        return { body: SESSION };
      });
      renderLogin(hub);

      await user.type(screen.getByLabelText(/username/i), "commander");
      await user.type(screen.getByLabelText(/password/i), "correct horse");
      await user.click(screen.getByRole("button", { name: /log in/i }));

      const pending = await screen.findByRole("button", { name: /logging in/i });
      expect(pending).toBeDisabled();
      release?.();
      await waitFor(() => expect(screen.queryByRole("button", { name: /logging in/i })).toBeNull());
    });
  });

  describe("Worker Node Tokens", () => {
    test("the console lists Workers with their last_seen_at_ms liveness", async () => {
      const { hub } = renderConsole(
        scriptedHub([
          worker(),
          worker({
            worker_id: "worker-9",
            name: "work-wsl-09",
            last_seen_at_ms: null,
            last_ack_seq_id: 0,
            status: "revoked",
            revoked_at_ms: NOW - 1_000,
          }),
        ]),
      );

      await screen.findByText("work-wsl-01");
      const rows = screen.getAllByRole("row");
      const live = within(rows[1] as HTMLElement);
      const never = within(rows[2] as HTMLElement);

      expect(live.getByText("work-wsl-01")).toBeTruthy();
      expect(live.getByText("worker-1")).toBeTruthy();
      expect(live.getByText(/last seen 20 s ago/)).toBeTruthy();
      expect(live.getByText("active")).toBeTruthy();
      expect(never.getByText(/never connected/)).toBeTruthy();
      expect(never.getByText("revoked")).toBeTruthy();
      expect(hub.requestsTo("GET", TOKENS_PATH)).toHaveLength(1);
    });

    test("issuing a Node Token shows the plaintext once, with a copy action", async () => {
      const user = userEvent.setup();
      const { hub, clipboard } = renderConsole();
      await screen.findByText("work-wsl-01");

      await user.type(screen.getByLabelText(/worker name/i), "work-wsl-02");
      await user.click(screen.getByRole("button", { name: /issue node token/i }));

      const issued = await screen.findByRole("status");
      expect(issued).toHaveTextContent("pnl_node_plaintext_once");
      expect(hub.requestsTo("POST", TOKENS_PATH)[0]?.body).toEqual({ name: "work-wsl-02" });
      expect(hub.requestsTo("POST", TOKENS_PATH)[0]?.headers[CSRF_HEADER.toLowerCase()]).toBe(
        "csrf-1",
      );

      await user.click(within(issued).getByRole("button", { name: /copy/i }));
      await waitFor(() => expect(clipboard.copied).toEqual(["pnl_node_plaintext_once"]));

      await user.click(within(issued).getByRole("button", { name: /stored it/i }));
      expect(screen.queryByText("pnl_node_plaintext_once")).toBeNull();
    });

    test("a refused issue keeps the plaintext hidden and reports why", async () => {
      const user = userEvent.setup();
      const hub = scriptedHub().fail(
        "POST",
        TOKENS_PATH,
        409,
        "worker_name_taken",
        "a live worker already holds that name",
      );
      renderConsole(hub);
      await screen.findByText("work-wsl-01");

      await user.type(screen.getByLabelText(/worker name/i), "work-wsl-01");
      await user.click(screen.getByRole("button", { name: /issue node token/i }));

      expect(await screen.findByRole("alert")).toHaveTextContent(
        "a live worker already holds that name",
      );
      expect(screen.queryByRole("status")).toBeNull();
    });

    test("revoking asks for confirmation and only then calls the Hub", async () => {
      const user = userEvent.setup();
      const hub = scriptedHub();
      renderConsole(hub);
      await screen.findByText("work-wsl-01");

      await user.click(screen.getByRole("button", { name: /^revoke$/i }));

      expect(await screen.findByText(/loses access immediately/i)).toBeTruthy();
      expect(hub.requestsTo("DELETE", `${TOKENS_PATH}/worker-1`)).toHaveLength(0);

      hub.reply("GET", TOKENS_PATH, {
        workers: [worker({ status: "revoked", revoked_at_ms: NOW })],
      });
      await user.click(screen.getByRole("button", { name: /confirm revoke/i }));

      await waitFor(() => expect(hub.requestsTo("DELETE", `${TOKENS_PATH}/worker-1`)).toHaveLength(1));
      expect(hub.requestsTo("DELETE", `${TOKENS_PATH}/worker-1`)[0]?.headers[
        CSRF_HEADER.toLowerCase()
      ]).toBe("csrf-1");
      // The Hub's own list is re-read, so the console never guesses at revocation state.
      await waitFor(() => expect(screen.getAllByText("revoked")).toHaveLength(1));
      expect(hub.requestsTo("GET", TOKENS_PATH)).toHaveLength(2);
    });

    test("cancelling the confirmation leaves the Worker alone", async () => {
      const user = userEvent.setup();
      const hub = scriptedHub();
      renderConsole(hub);
      await screen.findByText("work-wsl-01");

      await user.click(screen.getByRole("button", { name: /^revoke$/i }));
      await user.click(screen.getByRole("button", { name: /cancel/i }));

      expect(hub.requestsTo("DELETE", `${TOKENS_PATH}/worker-1`)).toHaveLength(0);
      expect(screen.getByText("active")).toBeTruthy();
    });

    test("destructive revoke dialog focuses the safe Cancel button by default and dismisses on cancel event", async () => {
      const user = userEvent.setup();
      const hub = scriptedHub();
      renderConsole(hub);
      await screen.findByText("work-wsl-01");

      await user.click(screen.getByRole("button", { name: /^revoke$/i }));
      const dialog = screen.getByTestId("revoke-dialog-worker-1");
      expect(dialog.tagName).toBe("DIALOG");
      expect(dialog.hasAttribute("open")).toBe(true);
      expect(dialog.getAttribute("role")).toBeNull();
      expect(dialog.getAttribute("aria-modal")).toBeNull();

      const cancelBtn = within(dialog).getByRole("button", { name: /cancel/i });
      expect(document.activeElement).toBe(cancelBtn);

      act(() => {
        dialog.dispatchEvent(new Event("cancel", { cancelable: true }));
      });
      expect(dialog.hasAttribute("open")).toBe(false);
    });
  });

  describe("formatLastSeen", () => {
    test("renders liveness as an age, and an absent Worker as never connected", () => {
      expect(formatLastSeen(null, NOW)).toBe("never connected");
      expect(formatLastSeen(NOW, NOW)).toBe("last seen just now");
      expect(formatLastSeen(NOW - 20_000, NOW)).toBe("last seen 20 s ago");
      expect(formatLastSeen(NOW - 5 * 60_000, NOW)).toBe("last seen 5 min ago");
      expect(formatLastSeen(NOW - 3 * 3_600_000, NOW)).toBe("last seen 3 h ago");
      expect(formatLastSeen(NOW - 2 * 86_400_000, NOW)).toBe("last seen 2 d ago");
    });
  });

  describe("Projects & Worker bindings (P0-12)", () => {
    test("registers a new project bound to an active Worker and excludes revoked Workers", async () => {
      const user = userEvent.setup();
      const createdProject: ProjectResponse = projectResponse({
        project_id: "proj-new",
        name: "panel-core",
        worker_id: "worker-1",
      });
      const hub = scriptedHub([
        worker({ worker_id: "worker-1", name: "work-wsl-01", status: "active" }),
        worker({
          worker_id: "worker-revoked",
          name: "work-old",
          status: "revoked",
          revoked_at_ms: NOW - 5_000,
        }),
      ])
        .reply("GET", PROJECTS_PATH, [])
        .reply("POST", PROJECTS_PATH, createdProject, 201);

      const client = new PanelClient({ fetch: hub.fetch });
      client.setCsrfToken(SESSION.csrf_token);
      const onProjectSaved = vi.fn();
      render(
        <AuthAndTokens
          client={client}
          session={SESSION}
          onSessionChange={vi.fn()}
          now={() => NOW}
          projects={[]}
          onProjectSaved={onProjectSaved}
        />,
      );

      await screen.findByText("work-wsl-01");
      const section = screen.getByTestId("projects-management");
      const workerSelect = within(section).getByLabelText(/assigned worker/i);
      expect(within(workerSelect).getByRole("option", { name: /work-wsl-01/i })).toBeTruthy();
      expect(within(workerSelect).queryByRole("option", { name: /work-old/i })).toBeNull();

      await user.type(within(section).getByLabelText(/project name/i), "panel-core");
      await user.selectOptions(workerSelect, "worker-1");
      await user.click(within(section).getByRole("button", { name: /register project/i }));

      await waitFor(() => expect(hub.requestsTo("POST", PROJECTS_PATH)).toHaveLength(1));
      const [request] = hub.requestsTo("POST", PROJECTS_PATH);
      expect(request?.body).toEqual({ name: "panel-core", worker_id: "worker-1" });
      expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
      expect(onProjectSaved).toHaveBeenCalledWith(createdProject, { select: false });
      expect(await within(section).findByTestId("project-created-status")).toHaveTextContent(
        /panel-core/,
      );
      expect(within(section).getByTestId("project-row-proj-new")).toBeTruthy();
    });

    test("rebinds an existing project to another active Worker via PATCH /api/v1/projects/{id}", async () => {
      const user = userEvent.setup();
      const existing = projectResponse({
        project_id: "proj-1",
        name: "Panel",
        worker_id: "worker-1",
      });
      const rebound: ProjectResponse = { ...existing, worker_id: "worker-2" };
      const hub = scriptedHub([
        worker({ worker_id: "worker-1", name: "work-wsl-01", status: "active" }),
        worker({ worker_id: "worker-2", name: "work-linux-02", status: "active" }),
      ])
        .reply("GET", PROJECTS_PATH, [existing])
        .reply("PATCH", `${PROJECTS_PATH}/proj-1`, rebound);

      const client = new PanelClient({ fetch: hub.fetch });
      client.setCsrfToken(SESSION.csrf_token);
      const onProjectSaved = vi.fn();
      render(
        <AuthAndTokens
          client={client}
          session={SESSION}
          onSessionChange={vi.fn()}
          now={() => NOW}
          projects={[existing]}
          onProjectSaved={onProjectSaved}
        />,
      );

      await screen.findByText("work-linux-02");
      const row = screen.getByTestId("project-row-proj-1");
      const rebindButton = within(row).getByRole("button", { name: /rebind worker/i });
      // Selecting the already-bound Worker leaves rebind disabled.
      expect(rebindButton).toBeDisabled();

      await user.selectOptions(within(row).getByLabelText(/worker for panel/i), "worker-2");
      expect(rebindButton).toBeEnabled();
      await user.click(rebindButton);

      await waitFor(() =>
        expect(hub.requestsTo("PATCH", `${PROJECTS_PATH}/proj-1`)).toHaveLength(1),
      );
      const [request] = hub.requestsTo("PATCH", `${PROJECTS_PATH}/proj-1`);
      expect(request?.body).toEqual({ worker_id: "worker-2" });
      expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
      expect(onProjectSaved).toHaveBeenCalledWith(rebound, { select: false });
      expect(await screen.findByTestId("project-rebind-status")).toHaveTextContent(
        /Rebound Panel to work-linux-02/,
      );
    });

    test("standalone ProjectRegistrationPanel fetches active Workers and registers a project", async () => {
      const user = userEvent.setup();
      const created = projectResponse({
        project_id: "proj-empty-1",
        name: "first-repo",
        worker_id: "worker-1",
      });
      const hub = scriptedHub([worker({ worker_id: "worker-1", name: "work-wsl-01" })]).reply(
        "POST",
        PROJECTS_PATH,
        created,
        201,
      );
      const client = new PanelClient({ fetch: hub.fetch });
      client.setCsrfToken(SESSION.csrf_token);
      const onCreated = vi.fn();

      render(<ProjectRegistrationPanel client={client} onProjectCreated={onCreated} />);

      const workerSelect = screen.getByLabelText(/assigned worker/i);
      await waitFor(() =>
        expect(within(workerSelect).getByRole("option", { name: /work-wsl-01/i })).toBeTruthy(),
      );
      await user.type(screen.getByLabelText(/project name/i), "first-repo");
      await user.selectOptions(workerSelect, "worker-1");
      await user.click(screen.getByRole("button", { name: /register project/i }));

      await waitFor(() => expect(onCreated).toHaveBeenCalledWith(created));
    });
  });

  describe("relative age periodic refresh", () => {
    test("refreshes Worker liveness every 30s and clears its interval on unmount", async () => {
      vi.useFakeTimers();
      const clearSpy = vi.spyOn(globalThis, "clearInterval");
      let currentNow = NOW;
      const hub = scriptedHub([worker({ last_seen_at_ms: NOW - 20_000 })]).reply(
        "GET",
        PROJECTS_PATH,
        [],
      );
      const client = new PanelClient({ fetch: hub.fetch });
      client.setCsrfToken(SESSION.csrf_token);

      const { unmount } = render(
        <AuthAndTokens
          client={client}
          session={SESSION}
          onSessionChange={vi.fn()}
          now={() => currentNow}
          projects={[]}
        />,
      );

      await act(async () => {
        await Promise.resolve();
      });
      expect(screen.getByText(/last seen 20 s ago/)).toBeTruthy();

      currentNow = NOW + 60_000;
      await act(async () => {
        vi.advanceTimersByTime(30_000);
      });
      expect(screen.getByText(/last seen 1 min ago/)).toBeTruthy();

      unmount();
      expect(clearSpy).toHaveBeenCalled();
      clearSpy.mockRestore();
    });

    test("displays project health summary and triggers POST /api/v1/projects/{id}/inspect", async () => {
      const user = userEvent.setup();
      const proj = projectResponse({
        project_id: "proj-health",
        name: "health-repo",
        worker_id: "worker-1",
        baseline_facts: {
          project_id: "proj-health",
          head_commit_sha: "abc1234",
          tech_stack: ["rust"],
          module_topology: [],
          build_and_test_cmds: ["cargo test"],
          health_findings: [
            {
              code: "agents_doc_bloat",
              severity: "warning",
              summary: "AGENTS.md is oversized",
              path: "<REPO_ROOT>/AGENTS.md",
            },
          ],
          scanned_at_ms: NOW,
        },
      });
      const hub = scriptedHub([worker({ worker_id: "worker-1", name: "work-1", status: "active" })])
        .reply("GET", PROJECTS_PATH, [proj])
        .reply("POST", "/api/v1/projects/proj-health/inspect", {
          project_id: "proj-health",
          worker_id: "worker-1",
          queued: true,
        }, 202);

      const client = new PanelClient({ fetch: hub.fetch });
      client.setCsrfToken(SESSION.csrf_token);
      render(
        <AuthAndTokens
          client={client}
          session={SESSION}
          onSessionChange={vi.fn()}
          now={() => NOW}
          projects={[proj]}
        />,
      );

      await screen.findByTestId("project-row-proj-health");
      expect(screen.getByTestId("project-row-proj-health")).toHaveTextContent(/1 suggestions/);

      await user.click(screen.getByTestId("inspect-project-proj-health"));
      await waitFor(() =>
        expect(hub.requestsTo("POST", "/api/v1/projects/proj-health/inspect")).toHaveLength(1),
      );
      expect(screen.getByTestId("project-health-details-proj-health")).toHaveTextContent(
        "AGENTS.md is oversized",
      );
    });
  });
});
