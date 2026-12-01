/**
 * The Auth & Tokens console: administrator login, Worker `Node Token` issuance, instant revocation,
 * and project registration / Worker binding management.
 *
 * `docs/specs/m5-panel-web.md` §Solution §5 and ticket M5-T1 spell the auth/token contract out, and
 * P0-12 extends the same administration surface with project registration (`POST /api/v1/projects`)
 * and Worker rebinding (`PATCH /api/v1/projects/{project_id}`):
 *
 * * **Login** posts to `POST /api/v1/auth/login`; a rejected password renders the Hub's own reason
 *   and leaves the shell signed out, while a `401` on any *other* route means the session expired
 *   and is handled by the shell (`api/client.ts` → `onUnauthorized`).
 * * **Issuance** shows the plaintext `Node Token` exactly once, inside a `role="status"` panel with
 *   a copy action, because the Hub stores only its SHA-256 and can never show it again. Dismissing
 *   the panel is irreversible by design — the token is not kept in component state afterwards.
 * * **Identity is the shell's.** The signed-in user is rendered once, in `App.tsx`; this view never
 *   repeats it, so the two cannot drift.
 * * **The Worker list** is the Hub's answer, not a local guess: `last_seen_at_ms` renders as an age
 *   (`never connected` until the Worker calls in), refreshed periodically so quiet views stay
 *   accurate, and every mutation re-reads the list.
 * * **Revocation** is two-step. A single misclick must not cut a Worker off mid-ticket, so the row
 *   asks for confirmation first and only then sends `DELETE /api/v1/admin/worker-tokens/{id}`.
 * * **Projects & Worker bindings** allow operators to register a project bound to an active Worker
 *   directly in the console and rebind any existing project to another active Worker.
 *
 * No domain type is declared here: `WorkerTokenSummary`, `ProjectResponse`, `SessionResponse` and
 * friends are the Hub envelopes from `api/hub_rest.ts`, which are themselves built out of M1's
 * generated types.
 */
import { useCallback, useEffect, useId, useState } from "react";
import type { FormEvent, ReactElement } from "react";

import { ApiError } from "../api/client";
import type { PanelClient } from "../api/client";
import type {
  IssueWorkerTokenResponse,
  ProjectResponse,
  SessionResponse,
  WorkerTokenSummary,
} from "../api/hub_rest";
import { formatLastSeen, messageOf } from "../lib/format";
import { useAgeTick } from "../lib/use_age_tick";

/** The clipboard write the copy action performs; `navigator.clipboard` in a browser. */
export interface ClipboardWriter {
  writeText(text: string): Promise<void>;
}

/** What the console needs from its shell. */
export interface AuthAndTokensProps {
  /** The REST client every action goes through. */
  client: PanelClient;
  /** The signed-in session, or `null` on the login screen. */
  session: SessionResponse | null;
  /** Called with the new session on login, and with `null` on logout or expiry. */
  onSessionChange: (session: SessionResponse | null) => void;
  /** Clock for the `last_seen_at_ms` ages, injected so a test reads a fixed "now". */
  now?: () => number;
  /** Clipboard override, injected so a test can assert the copied plaintext. */
  clipboard?: ClipboardWriter;
  /** Live projects list from the shell store; when omitted, fetched from the Hub on mount. */
  projects?: readonly ProjectResponse[];
  /** Invoked when a project is registered or rebound so the shell can reflect it immediately. */
  onProjectSaved?: (project: ProjectResponse, options?: { select?: boolean }) => void;
}

/** What the reusable project-registration form needs. */
export interface ProjectRegistrationPanelProps {
  /** The REST client `createProject` (and optional `workerTokens`) goes through. */
  client: PanelClient;
  /** Known Workers when the parent already loaded them; fetched on mount when omitted. */
  workers?: readonly WorkerTokenSummary[];
  /** Invoked with the Hub's created `ProjectResponse`. */
  onProjectCreated?: (project: ProjectResponse) => void;
  /** Optional heading text above the form. */
  heading?: string;
}

/**
 * Reusable project registration form (`POST /api/v1/projects`).
 *
 * Rendered both in the empty-project Spec Studio shell state (so an operator with no projects yet
 * can bind one without hunting through menus) and inside the Worker Tokens & Projects console.
 */
export function ProjectRegistrationPanel({
  client,
  workers,
  onProjectCreated,
  heading = "Register a project",
}: ProjectRegistrationPanelProps): ReactElement {
  const idPrefix = useId();
  const [fetchedWorkers, setFetchedWorkers] = useState<WorkerTokenSummary[] | null>(null);
  const [projectName, setProjectName] = useState("");
  const [workerId, setWorkerId] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [created, setCreated] = useState<ProjectResponse | null>(null);

  useEffect(() => {
    if (workers !== undefined) return;
    let cancelled = false;
    void (async () => {
      try {
        const list = await client.workerTokens();
        if (!cancelled) setFetchedWorkers(list.workers);
      } catch {
        if (!cancelled) setFetchedWorkers([]);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, workers]);

  const availableWorkers = workers ?? fetchedWorkers ?? [];
  const activeWorkers = availableWorkers.filter((worker) => worker.status === "active");

  async function submit(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    const trimmed = projectName.trim();
    if (trimmed === "") return;
    setSubmitting(true);
    setError(null);
    setCreated(null);
    try {
      const project = await client.createProject({
        name: trimmed,
        worker_id: workerId === "" ? null : workerId,
      });
      setProjectName("");
      setWorkerId("");
      setCreated(project);
      onProjectCreated?.(project);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSubmitting(false);
    }
  }

  const nameInputId = `${idPrefix}-project-name`;
  const workerSelectId = `${idPrefix}-project-worker`;

  return (
    <div className="project-registration" data-testid="project-registration">
      <h3>{heading}</h3>
      <form
        className="project-register-form"
        data-testid="register-project-form"
        onSubmit={(event) => void submit(event)}
      >
        <div className="field">
          <label htmlFor={nameInputId}>Project name</label>
          <input
            id={nameInputId}
            name="project-name"
            placeholder="panel"
            value={projectName}
            onChange={(event) => setProjectName(event.target.value)}
          />
        </div>
        <div className="field">
          <label htmlFor={workerSelectId}>Assigned worker</label>
          <select
            id={workerSelectId}
            name="project-worker"
            value={workerId}
            onChange={(event) => setWorkerId(event.target.value)}
          >
            <option value="">Unassigned (bind later)</option>
            {activeWorkers.map((worker) => (
              <option key={worker.worker_id} value={worker.worker_id}>
                {worker.name} ({worker.worker_id})
              </option>
            ))}
          </select>
        </div>
        <button type="submit" disabled={submitting || projectName.trim() === ""}>
          {submitting ? "Registering…" : "Register project"}
        </button>
      </form>
      {error !== null && <p role="alert">{error}</p>}
      {created !== null && (
        <p role="status" className="project-status" data-testid="project-created-status">
          Registered project <strong>{created.name}</strong> (<code>{created.project_id}</code>)
          {created.worker_id !== null ? ` bound to ${created.worker_id}` : " (unassigned)"}.
        </p>
      )}
    </div>
  );
}

/** The Auth & Tokens view. */
export function AuthAndTokens({
  client,
  session,
  onSessionChange,
  now = () => Date.now(),
  clipboard,
  projects,
  onProjectSaved,
}: AuthAndTokensProps): ReactElement {
  if (session === null) {
    return <LoginPanel client={client} onSessionChange={onSessionChange} />;
  }
  return (
    <TokenConsole
      client={client}
      now={now}
      {...(clipboard === undefined ? {} : { clipboard })}
      {...(projects === undefined ? {} : { projects })}
      {...(onProjectSaved === undefined ? {} : { onProjectSaved })}
    />
  );
}

/** The administrator login screen. */
function LoginPanel({
  client,
  onSessionChange,
}: {
  client: PanelClient;
  onSessionChange: (session: SessionResponse | null) => void;
}): ReactElement {
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    setPending(true);
    setError(null);
    try {
      const session = await client.login({ username, password });
      onSessionChange(session);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setPending(false);
    }
  }

  return (
    <section className="login" aria-labelledby="login-title">
      <h1 id="login-title">Administrator login</h1>
      <form onSubmit={(event) => void submit(event)}>
        <label htmlFor="login-username">Username</label>
        <input
          id="login-username"
          name="username"
          autoComplete="username"
          value={username}
          onChange={(event) => setUsername(event.target.value)}
        />
        <label htmlFor="login-password">Password</label>
        <input
          id="login-password"
          name="password"
          type="password"
          autoComplete="current-password"
          value={password}
          onChange={(event) => setPassword(event.target.value)}
        />
        <button type="submit" disabled={pending}>
          {pending ? "Logging in…" : "Log in"}
        </button>
      </form>
      {error !== null && <p role="alert">{error}</p>}
    </section>
  );
}

/** The signed-in Worker Node Token & Project management console. */
function TokenConsole({
  client,
  now,
  clipboard,
  projects,
  onProjectSaved,
}: {
  client: PanelClient;
  now: () => number;
  clipboard?: ClipboardWriter;
  projects?: readonly ProjectResponse[];
  onProjectSaved?: (project: ProjectResponse, options?: { select?: boolean }) => void;
}): ReactElement {
  useAgeTick();

  const [workers, setWorkers] = useState<WorkerTokenSummary[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [issuing, setIssuing] = useState(false);
  const [issueError, setIssueError] = useState<string | null>(null);
  const [issued, setIssued] = useState<IssueWorkerTokenResponse | null>(null);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const [confirming, setConfirming] = useState<string | null>(null);
  const [revoking, setRevoking] = useState<string | null>(null);
  const [revokeError, setRevokeError] = useState<string | null>(null);

  const [fetchedProjects, setFetchedProjects] = useState<ProjectResponse[]>([]);
  const [localProjects, setLocalProjects] = useState<Record<string, ProjectResponse>>({});
  const [rebindDrafts, setRebindDrafts] = useState<Record<string, string>>({});
  const [rebindingId, setRebindingId] = useState<string | null>(null);
  const [rebindError, setRebindError] = useState<string | null>(null);
  const [rebindStatus, setRebindStatus] = useState<string | null>(null);

  const refresh = useCallback(async (): Promise<void> => {
    try {
      const list = await client.workerTokens();
      setWorkers(list.workers);
      setListError(null);
    } catch (failure) {
      setListError(messageOf(failure));
    }
  }, [client]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (projects !== undefined) return;
    let cancelled = false;
    void (async () => {
      try {
        const list = await client.projects();
        if (!cancelled) setFetchedProjects(list);
      } catch (failure) {
        if (cancelled) return;
        // Standalone test fixtures that only stub worker-token endpoints return 404 here.
        if (failure instanceof ApiError && failure.status === 404) {
          setFetchedProjects([]);
        }
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, projects]);

  const nowMs = now();
  const activeWorkers = (workers ?? []).filter((worker) => worker.status === "active");
  const displayedProjects = mergeProjects(projects ?? fetchedProjects, localProjects);

  async function issue(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    setIssuing(true);
    setIssueError(null);
    try {
      const token = await client.issueWorkerToken({ name: name.trim() });
      setIssued(token);
      setCopyState("idle");
      setName("");
      await refresh();
    } catch (failure) {
      setIssueError(messageOf(failure));
    } finally {
      setIssuing(false);
    }
  }

  async function copy(): Promise<void> {
    if (issued === null) return;
    const writer: ClipboardWriter = clipboard ?? {
      writeText: (text) => {
        const available = globalThis.navigator?.clipboard;
        if (available === undefined) throw new Error("the clipboard is unavailable");
        return available.writeText(text);
      },
    };
    try {
      await writer.writeText(issued.node_token);
      setCopyState("copied");
    } catch {
      setCopyState("failed");
    }
  }

  async function revoke(workerId: string): Promise<void> {
    setRevoking(workerId);
    setRevokeError(null);
    try {
      await client.revokeWorkerToken(workerId);
      setConfirming(null);
      // The Hub is the authority on revocation, so the row is re-read rather than patched locally.
      await refresh();
    } catch (failure) {
      setRevokeError(messageOf(failure));
    } finally {
      setRevoking(null);
    }
  }

  function handleProjectCreated(project: ProjectResponse): void {
    setLocalProjects((current) => ({ ...current, [project.project_id]: project }));
    onProjectSaved?.(project, { select: false });
  }

  async function rebind(project: ProjectResponse, targetWorkerId: string): Promise<void> {
    if (targetWorkerId === "") return;
    setRebindingId(project.project_id);
    setRebindError(null);
    setRebindStatus(null);
    try {
      const updated = await client.rebindProjectWorker(project.project_id, targetWorkerId);
      setLocalProjects((current) => ({ ...current, [updated.project_id]: updated }));
      setRebindDrafts((current) => {
        const next = { ...current };
        delete next[project.project_id];
        return next;
      });
      onProjectSaved?.(updated, { select: false });
      const workerName =
        activeWorkers.find((worker) => worker.worker_id === targetWorkerId)?.name ?? targetWorkerId;
      setRebindStatus(`Rebound ${updated.name} to ${workerName}.`);
    } catch (failure) {
      setRebindError(messageOf(failure));
    } finally {
      setRebindingId(null);
    }
  }

  return (
    <section className="tokens" aria-labelledby="tokens-title">
      <h1 id="tokens-title">Worker node tokens</h1>

      <form className="issue" onSubmit={(event) => void issue(event)}>
        <label htmlFor="worker-name">Worker name</label>
        <input
          id="worker-name"
          name="worker-name"
          placeholder="work-wsl-01"
          value={name}
          onChange={(event) => setName(event.target.value)}
        />
        <button type="submit" disabled={issuing || name.trim() === ""}>
          {issuing ? "Issuing…" : "Issue Node Token"}
        </button>
      </form>

      {issueError !== null && <p role="alert">{issueError}</p>}

      {issued !== null && (
        <div role="status" aria-live="polite" className="issued">
          <p>
            Node Token for <strong>{issued.name}</strong> — this is the only time the Hub will show
            it. Copy it into the Worker configuration now.
          </p>
          <code>{issued.node_token}</code>
          <button type="button" onClick={() => void copy()}>
            Copy
          </button>
          <button
            type="button"
            onClick={() => {
              // Deliberate: the plaintext leaves component state and is unrecoverable afterwards.
              setIssued(null);
              setCopyState("idle");
            }}
          >
            Stored it
          </button>
          {copyState === "copied" && <span className="copy-state">Copied to the clipboard</span>}
          {copyState === "failed" && (
            <span className="copy-state">Copy failed — select the token and copy it manually.</span>
          )}
        </div>
      )}

      {listError !== null && <p role="alert">{listError}</p>}
      {revokeError !== null && <p role="alert">{revokeError}</p>}

      <table className="workers">
        <thead>
          <tr>
            <th scope="col">Worker</th>
            <th scope="col">Worker id</th>
            <th scope="col">Liveness</th>
            <th scope="col">Status</th>
            <th scope="col">Access</th>
          </tr>
        </thead>
        <tbody>
          {workers?.map((worker) => (
            <tr key={worker.worker_id}>
              <td>{worker.name}</td>
              <td>
                <code>{worker.worker_id}</code>
              </td>
              <td>{formatLastSeen(worker.last_seen_at_ms, nowMs)}</td>
              <td>{worker.status}</td>
              <td>
                {confirming === worker.worker_id ? (
                  <span className="confirm">
                    Revoke <strong>{worker.name}</strong>? It loses access immediately.
                    <button
                      type="button"
                      disabled={revoking !== null}
                      onClick={() => void revoke(worker.worker_id)}
                    >
                      {revoking === worker.worker_id ? "Revoking…" : "Confirm revoke"}
                    </button>
                    <button type="button" onClick={() => setConfirming(null)}>
                      Cancel
                    </button>
                  </span>
                ) : (
                  <button
                    type="button"
                    disabled={worker.status !== "active"}
                    onClick={() => setConfirming(worker.worker_id)}
                  >
                    Revoke
                  </button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {workers === null && listError === null && <p>Loading Workers…</p>}
      {workers !== null && workers.length === 0 && (
        <p>No Worker has registered a Node Token yet.</p>
      )}

      <section
        className="projects-section"
        aria-labelledby="projects-title"
        data-testid="projects-management"
      >
        <h2 id="projects-title">Projects &amp; Worker bindings</h2>

        <ProjectRegistrationPanel
          client={client}
          workers={workers ?? []}
          onProjectCreated={handleProjectCreated}
        />

        {rebindError !== null && <p role="alert">{rebindError}</p>}
        {rebindStatus !== null && (
          <p role="status" className="project-status" data-testid="project-rebind-status">
            {rebindStatus}
          </p>
        )}

        {displayedProjects.length === 0 ? (
          <p className="hint">No project has been registered yet.</p>
        ) : (
          <table className="projects-table" data-testid="projects-table">
            <thead>
              <tr>
                <th scope="col">Project</th>
                <th scope="col">Project id</th>
                <th scope="col">Stage</th>
                <th scope="col">Assigned worker</th>
                <th scope="col">Action</th>
              </tr>
            </thead>
            <tbody>
              {displayedProjects.map((project) => {
                const currentWorkerId = project.worker_id ?? "";
                const selectedWorkerId = rebindDrafts[project.project_id] ?? currentWorkerId;
                const currentIsActive = activeWorkers.some(
                  (worker) => worker.worker_id === currentWorkerId,
                );
                const selectedIsActive = activeWorkers.some(
                  (worker) => worker.worker_id === selectedWorkerId,
                );
                const canRebind =
                  rebindingId === null &&
                  selectedWorkerId !== "" &&
                  selectedWorkerId !== currentWorkerId &&
                  selectedIsActive;

                return (
                  <tr key={project.project_id} data-testid={`project-row-${project.project_id}`}>
                    <td>{project.name}</td>
                    <td>
                      <code>{project.project_id}</code>
                    </td>
                    <td>{project.current_stage}</td>
                    <td>
                      <select
                        aria-label={`Worker for ${project.name}`}
                        value={selectedWorkerId}
                        disabled={rebindingId === project.project_id}
                        onChange={(event) =>
                          setRebindDrafts((current) => ({
                            ...current,
                            [project.project_id]: event.target.value,
                          }))
                        }
                      >
                        {currentWorkerId === "" && <option value="">Unassigned</option>}
                        {currentWorkerId !== "" && !currentIsActive && (
                          <option value={currentWorkerId}>{currentWorkerId} (inactive)</option>
                        )}
                        {activeWorkers.map((worker) => (
                          <option key={worker.worker_id} value={worker.worker_id}>
                            {worker.name} ({worker.worker_id})
                          </option>
                        ))}
                      </select>
                    </td>
                    <td>
                      <button
                        type="button"
                        disabled={!canRebind}
                        onClick={() => void rebind(project, selectedWorkerId)}
                      >
                        {rebindingId === project.project_id ? "Rebinding…" : "Rebind worker"}
                      </button>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
      </section>
    </section>
  );
}

/** Merge base projects with locally created/rebound overrides, ordered stably by `project_id`. */
function mergeProjects(
  base: readonly ProjectResponse[],
  overrides: Readonly<Record<string, ProjectResponse>>,
): ProjectResponse[] {
  const byId = new Map<string, ProjectResponse>();
  for (const project of base) byId.set(project.project_id, project);
  for (const [id, project] of Object.entries(overrides)) {
    const existing = byId.get(id);
    byId.set(
      id,
      existing === undefined ? project : { ...existing, worker_id: project.worker_id },
    );
  }
  return [...byId.values()].sort((a, b) => a.project_id.localeCompare(b.project_id));
}
