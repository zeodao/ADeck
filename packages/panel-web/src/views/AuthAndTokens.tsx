/**
 * The Auth & Tokens console: administrator login, Worker `Node Token` issuance, instant revocation
 * (via native `<dialog>` confirmation), and project registration / Worker binding management.
 *
 * @see docs/specs/m5-panel-web.md §Solution §5
 * @see docs/specs/panel-web-ui-redesign.md §6.5
 */
import "../i18n";
import {
  Check,
  Copy,
  FolderPlus,
  KeyRound,
  Link2,
  Radar,
  ShieldAlert,
  Trash2,
} from "lucide-react";
import { Fragment, useCallback, useEffect, useId, useState } from "react";
import type { FormEvent, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { ApiError } from "../api/client";
import type { PanelClient } from "../api/client";
import type {
  IssueWorkerTokenResponse,
  ProjectResponse,
  SessionResponse,
  WorkerTokenSummary,
} from "../api/hub_rest";
import { LocaleToggle, ThemeToggle } from "../components/layout";
import { AlertBanner, Badge, Button, Card, ConfirmDialog, HeadingTooltip, StatusDot } from "../components/ui";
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

const INPUT_CLASS =
  "w-full h-9 rounded-lg border border-border-subtle bg-canvas px-3 text-sm text-ink placeholder:text-ink-muted transition-colors hover:border-border-strong focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

const SELECT_CLASS =
  "w-full h-9 rounded-lg border border-border-subtle bg-canvas px-2.5 text-sm text-ink transition-colors hover:border-border-strong focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

/**
 * Reusable project registration form (`POST /api/v1/projects`).
 */
export function ProjectRegistrationPanel({
  client,
  workers,
  onProjectCreated,
  heading,
}: ProjectRegistrationPanelProps): ReactElement {
  const { t } = useTranslation();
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
    <Card surface="subtle" className="space-y-3" data-testid="project-registration">
      <div className="flex items-center gap-2">
        <FolderPlus className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
        <h3 className="text-sm font-semibold text-ink m-0">
          {heading ?? t("auth.registration.defaultHeading")}
        </h3>
      </div>

      <form
        className="grid grid-cols-1 gap-3 sm:grid-cols-12 sm:items-end"
        data-testid="register-project-form"
        onSubmit={(event) => void submit(event)}
      >
        <div className="space-y-1 sm:col-span-5">
          <label htmlFor={nameInputId} className="block text-xs font-medium text-ink-secondary">
            {t("auth.registration.projectName")}
          </label>
          <input
            id={nameInputId}
            name="project-name"
            placeholder={t("auth.registration.projectNamePlaceholder")}
            value={projectName}
            onChange={(event) => setProjectName(event.target.value)}
            className={INPUT_CLASS}
          />
        </div>

        <div className="space-y-1 sm:col-span-4">
          <label htmlFor={workerSelectId} className="block text-xs font-medium text-ink-secondary">
            {t("auth.registration.assignedWorker")}
          </label>
          <select
            id={workerSelectId}
            name="project-worker"
            value={workerId}
            onChange={(event) => setWorkerId(event.target.value)}
            className={SELECT_CLASS}
          >
            <option value="">{t("auth.registration.unassignedOption")}</option>
            {activeWorkers.map((worker) => (
              <option key={worker.worker_id} value={worker.worker_id}>
                {worker.name} ({worker.worker_id})
              </option>
            ))}
          </select>
        </div>

        <div className="sm:col-span-3">
          <Button
            type="submit"
            variant="primary"
            className="w-full"
            disabled={submitting || projectName.trim() === ""}
          >
            {submitting ? t("auth.registration.submitting") : t("auth.registration.submit")}
          </Button>
        </div>
      </form>

      {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
      {created !== null && (
        <AlertBanner tone="success" data-testid="project-created-status">
          {t("auth.registration.registeredPrefix")} <strong>{created.name}</strong> (
          <code className="font-mono-tabular text-xs">{created.project_id}</code>){" "}
          {created.worker_id !== null
            ? t("auth.registration.boundTo", { workerId: created.worker_id })
            : t("auth.registration.unassignedSuffix")}
          .
        </AlertBanner>
      )}
    </Card>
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
  const { t } = useTranslation();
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
    <div className="relative min-h-dvh flex flex-col items-center justify-center overflow-hidden bg-canvas px-4 py-10">
      <div className="silk-backdrop" aria-hidden="true" />
      <div className="grain-layer" aria-hidden="true" />

      {/* Subtle ambient glow */}
      <div
        aria-hidden="true"
        className="pointer-events-none absolute -top-28 left-1/2 h-80 w-[44rem] -translate-x-1/2 rounded-full opacity-25 blur-3xl"
        style={{
          background:
            "radial-gradient(circle at center, var(--accent-primary), transparent 70%)",
        }}
      />

      <div className="absolute top-4 right-4 z-10 flex items-center gap-2">
        <ThemeToggle compact />
        <LocaleToggle compact />
      </div>

      <section
        className="relative z-10 w-full max-w-md rounded-2xl border border-border-strong bg-panel/92 p-6 sm:p-8 shadow-elevated backdrop-blur-xl space-y-6"
        aria-labelledby="login-title"
      >
        <div
          aria-hidden="true"
          className="pointer-events-none absolute inset-x-8 -top-px h-px"
          style={{
            background:
              "linear-gradient(90deg, transparent, color-mix(in oklab, var(--accent-primary) 75%, transparent), transparent)",
          }}
        />
        <div className="space-y-2.5 text-center">
          <div className="brand-mark mx-auto flex size-12 items-center justify-center rounded-xl text-white">
            <Radar className="size-6" strokeWidth={1.75} aria-hidden="true" />
          </div>
          <HeadingTooltip content={t("auth.loginSubtitle")}>
            <h1 id="login-title" className="text-xl font-semibold tracking-tight text-ink m-0">
              {t("auth.loginTitle")}
            </h1>
          </HeadingTooltip>
        </div>

        <form className="space-y-4" onSubmit={(event) => void submit(event)}>
          <div className="space-y-1.5">
            <label htmlFor="login-username" className="block text-xs font-medium text-ink-secondary">
              {t("auth.username")}
            </label>
            <input
              id="login-username"
              name="username"
              autoComplete="username"
              value={username}
              onChange={(event) => setUsername(event.target.value)}
              className={`${INPUT_CLASS} h-10 bg-well/70`}
            />
          </div>

          <div className="space-y-1.5">
            <label htmlFor="login-password" className="block text-xs font-medium text-ink-secondary">
              {t("auth.password")}
            </label>
            <input
              id="login-password"
              name="password"
              type="password"
              autoComplete="current-password"
              value={password}
              onChange={(event) => setPassword(event.target.value)}
              className={`${INPUT_CLASS} h-10 bg-well/70`}
            />
          </div>

          <Button type="submit" variant="primary" className="w-full h-10 rounded-lg" disabled={pending}>
            {pending ? t("auth.loggingIn") : t("auth.loginButton")}
          </Button>
        </form>

        {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
      </section>
    </div>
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
  const { t } = useTranslation();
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
  const [inspectingId, setInspectingId] = useState<string | null>(null);
  const [expandedHealthIds, setExpandedHealthIds] = useState<Record<string, boolean>>({});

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
      await refresh();
    } catch (failure) {
      setConfirming(null);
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
      setRebindStatus(t("auth.projects.reboundStatus", { project: updated.name, worker: workerName }));
    } catch (failure) {
      setRebindError(messageOf(failure));
    } finally {
      setRebindingId(null);
    }
  }

  async function inspectProject(project: ProjectResponse): Promise<void> {
    setInspectingId(project.project_id);
    setRebindError(null);
    setRebindStatus(null);
    try {
      const reply = await client.inspectProject(project.project_id);
      setRebindStatus(
        t("auth.projects.inspectQueued", {
          project: project.name,
          worker: reply.worker_id,
        }),
      );
      setExpandedHealthIds((current) => ({ ...current, [project.project_id]: true }));
    } catch (failure) {
      setRebindError(messageOf(failure));
    } finally {
      setInspectingId(null);
    }
  }

  return (
    <section className="space-y-6" aria-labelledby="tokens-title">
      <header className="space-y-1">
        <div className="flex items-center gap-2">
          <KeyRound className="size-5 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <HeadingTooltip content={t("auth.tokensSubtitle")}>
            <h1 id="tokens-title" className="text-xl font-semibold tracking-tight text-ink m-0">
              {t("auth.tokensTitle")}
            </h1>
          </HeadingTooltip>
        </div>
      </header>

      {/* Issue Node Token Card */}
      <Card className="space-y-4">
        <form
          className="flex flex-col gap-3 sm:flex-row sm:items-end"
          onSubmit={(event) => void issue(event)}
        >
          <div className="flex-1 space-y-1">
            <label htmlFor="worker-name" className="block text-xs font-medium text-ink-secondary">
              {t("auth.workerName")}
            </label>
            <input
              id="worker-name"
              name="worker-name"
              placeholder={t("auth.workerNamePlaceholder")}
              value={name}
              onChange={(event) => setName(event.target.value)}
              className={INPUT_CLASS}
            />
          </div>
          <Button type="submit" variant="primary" disabled={issuing || name.trim() === ""}>
            <KeyRound className="size-4" strokeWidth={1.75} aria-hidden="true" />
            <span>{issuing ? t("auth.issuing") : t("auth.issueButton")}</span>
          </Button>
        </form>

        {issueError !== null && <AlertBanner tone="danger">{issueError}</AlertBanner>}

        {issued !== null && (
          <div
            role="status"
            aria-live="polite"
            className="rounded-md border border-success-border border-l-4 border-l-success bg-success-bg p-4 space-y-3"
          >
            <div className="flex items-start gap-2.5 text-sm text-ink">
              <ShieldAlert
                className="mt-0.5 size-4 shrink-0 text-success"
                strokeWidth={1.75}
                aria-hidden="true"
              />
              <p className="m-0">
                {t("auth.issuedPrefix")} <strong>{issued.name}</strong> {t("auth.issuedSuffix")}
              </p>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <code className="font-mono-tabular min-w-[200px] flex-1 break-all rounded-sm border border-border-strong bg-canvas px-3 py-2 text-xs text-ink select-all">
                {issued.node_token}
              </code>
              <Button variant="secondary" size="sm" onClick={() => void copy()}>
                {copyState === "copied" ? (
                  <Check className="size-3.5 text-success" strokeWidth={1.75} aria-hidden="true" />
                ) : (
                  <Copy className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                )}
                <span>{t("common.copy")}</span>
              </Button>
              <Button
                variant="primary"
                size="sm"
                onClick={() => {
                  setIssued(null);
                  setCopyState("idle");
                }}
              >
                {t("auth.storedIt")}
              </Button>
            </div>
            {copyState === "copied" && (
              <p className="text-xs font-medium text-success m-0">{t("common.copied")}</p>
            )}
            {copyState === "failed" && (
              <p className="text-xs font-medium text-danger m-0">{t("common.copyFailed")}</p>
            )}
          </div>
        )}
      </Card>

      {listError !== null && <AlertBanner tone="danger">{listError}</AlertBanner>}
      {revokeError !== null && <AlertBanner tone="danger">{revokeError}</AlertBanner>}

      {/* Worker Table */}
      <Card className="p-0 overflow-hidden">
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-sm">
            <thead>
              <tr className="border-b border-border-subtle bg-elevated text-xs font-semibold text-ink-secondary">
                <th scope="col" className="px-4 py-2.5">
                  {t("auth.workersTable.worker")}
                </th>
                <th scope="col" className="px-4 py-2.5">
                  {t("auth.workersTable.workerId")}
                </th>
                <th scope="col" className="px-4 py-2.5">
                  {t("auth.workersTable.liveness")}
                </th>
                <th scope="col" className="px-4 py-2.5">
                  {t("auth.workersTable.status")}
                </th>
                <th scope="col" className="px-4 py-2.5 text-right">
                  {t("auth.workersTable.access")}
                </th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-subtle">
              {workers?.map((worker) => {
                const isActive = worker.status === "active";
                return (
                  <tr key={worker.worker_id} className="hover:bg-subtle/60 transition-colors">
                    <td className="px-4 py-3 font-medium text-ink whitespace-nowrap">
                      {worker.name}
                    </td>
                    <td className="px-4 py-3 whitespace-nowrap">
                      <code className="font-mono-tabular rounded border border-border-subtle bg-subtle px-1.5 py-0.5 text-xs text-ink-secondary">
                        {worker.worker_id}
                      </code>
                    </td>
                    <td className="font-mono-tabular px-4 py-3 text-xs text-ink-secondary whitespace-nowrap">
                      {formatLastSeen(worker.last_seen_at_ms, nowMs)}
                    </td>
                    <td className="px-4 py-3 whitespace-nowrap">
                      <Badge tone={isActive ? "success" : "danger"}>
                        <StatusDot tone={isActive ? "success" : "danger"} pulse={isActive} />
                        <span>{isActive ? t("auth.statusActive") : t("auth.statusRevoked")}</span>
                      </Badge>
                    </td>
                    <td className="px-4 py-3 text-right whitespace-nowrap">
                      <Button
                        variant="danger"
                        size="sm"
                        disabled={!isActive}
                        onClick={() => setConfirming(worker.worker_id)}
                      >
                        <Trash2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                        <span>{t("auth.revoke.button")}</span>
                      </Button>

                      <ConfirmDialog
                        open={confirming === worker.worker_id}
                        title={t("auth.revoke.confirmTitle")}
                        description={t("auth.revoke.confirmPrompt", { name: worker.name })}
                        confirmLabel={
                          revoking === worker.worker_id
                            ? t("auth.revoke.revoking")
                            : t("auth.revoke.confirmButton")
                        }
                        cancelLabel={t("common.cancel")}
                        destructive
                        busy={revoking !== null}
                        testId={`revoke-dialog-${worker.worker_id}`}
                        onConfirm={() => void revoke(worker.worker_id)}
                        onCancel={() => setConfirming(null)}
                      />
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>

        {workers === null && listError === null && (
          <p className="px-4 py-6 text-center text-sm text-ink-secondary m-0">
            {t("auth.loadingWorkers")}
          </p>
        )}
        {workers !== null && workers.length === 0 && (
          <p className="px-4 py-6 text-center text-sm text-ink-secondary m-0">
            {t("auth.noWorkers")}
          </p>
        )}
      </Card>

      {/* Projects & Worker bindings */}
      <Card className="space-y-4" aria-labelledby="projects-title" data-testid="projects-management">
        <div className="flex items-center gap-2">
          <Link2 className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <h2 id="projects-title" className="text-base font-semibold text-ink m-0">
            {t("auth.projects.title")}
          </h2>
        </div>

        <ProjectRegistrationPanel
          client={client}
          workers={workers ?? []}
          onProjectCreated={handleProjectCreated}
        />

        {rebindError !== null && <AlertBanner tone="danger">{rebindError}</AlertBanner>}
        {rebindStatus !== null && (
          <AlertBanner tone="success" data-testid="project-rebind-status">
            {rebindStatus}
          </AlertBanner>
        )}

        {displayedProjects.length === 0 ? (
          <p className="text-sm text-ink-muted m-0">{t("auth.projects.empty")}</p>
        ) : (
          <div className="overflow-x-auto rounded-md border border-border-subtle">
            <table
              className="w-full border-collapse text-left text-sm"
              data-testid="projects-table"
            >
              <thead>
                <tr className="border-b border-border-subtle bg-elevated text-xs font-semibold text-ink-secondary">
                  <th scope="col" className="px-4 py-2.5">
                    {t("auth.projects.table.project")}
                  </th>
                  <th scope="col" className="px-4 py-2.5">
                    {t("auth.projects.table.projectId")}
                  </th>
                  <th scope="col" className="px-4 py-2.5">
                    {t("auth.projects.table.stage")}
                  </th>
                  <th scope="col" className="px-4 py-2.5">
                    {t("auth.projects.table.assignedWorker")}
                  </th>
                  <th scope="col" className="px-4 py-2.5">
                    {t("auth.projects.table.health")}
                  </th>
                  <th scope="col" className="px-4 py-2.5 text-right">
                    {t("auth.projects.table.action")}
                  </th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border-subtle">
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

                  const findings = project.baseline_facts?.health_findings ?? [];
                  const hasBaseline = project.baseline_facts !== null;
                  const healthExpanded = expandedHealthIds[project.project_id] ?? false;
                  const canInspect =
                    inspectingId === null &&
                    !project.is_anonymous &&
                    project.worker_id !== null;

                  return (
                    <Fragment key={project.project_id}>
                    <tr
                      data-testid={`project-row-${project.project_id}`}
                      className="hover:bg-subtle/60 transition-colors"
                    >
                      <td className="px-4 py-3 font-medium text-ink whitespace-nowrap">
                        {project.name}
                      </td>
                      <td className="px-4 py-3 whitespace-nowrap">
                        <code className="font-mono-tabular rounded border border-border-subtle bg-subtle px-1.5 py-0.5 text-xs text-ink-secondary">
                          {project.project_id}
                        </code>
                      </td>
                      <td className="px-4 py-3 whitespace-nowrap">
                        <Badge tone="info">{project.current_stage}</Badge>
                      </td>
                      <td className="px-4 py-3">
                        <select
                          aria-label={t("auth.projects.workerForProjectAria", {
                            name: project.name,
                          })}
                          value={selectedWorkerId}
                          disabled={rebindingId === project.project_id}
                          onChange={(event) =>
                            setRebindDrafts((current) => ({
                              ...current,
                              [project.project_id]: event.target.value,
                            }))
                          }
                          className="h-8 min-w-[180px] rounded-sm border border-border-subtle bg-canvas px-2 text-xs text-ink focus-visible:border-accent"
                        >
                          {currentWorkerId === "" && (
                            <option value="">{t("auth.projects.unassigned")}</option>
                          )}
                          {currentWorkerId !== "" && !currentIsActive && (
                            <option value={currentWorkerId}>
                              {currentWorkerId} {t("auth.projects.inactiveSuffix")}
                            </option>
                          )}
                          {activeWorkers.map((worker) => (
                            <option key={worker.worker_id} value={worker.worker_id}>
                              {worker.name} ({worker.worker_id})
                            </option>
                          ))}
                        </select>
                      </td>
                      <td className="px-4 py-3 whitespace-nowrap">
                        <div className="flex items-center gap-2">
                          {!hasBaseline ? (
                            <Badge tone="neutral">{t("auth.projects.healthNotScanned")}</Badge>
                          ) : findings.length === 0 ? (
                            <Badge tone="success">{t("auth.projects.healthHealthy")}</Badge>
                          ) : (
                            <Badge tone="warning">
                              {t("auth.projects.healthSuggestions", { count: findings.length })}
                            </Badge>
                          )}
                          {hasBaseline && findings.length > 0 && (
                            <Button
                              variant="ghost"
                              size="sm"
                              aria-expanded={healthExpanded}
                              onClick={() =>
                                setExpandedHealthIds((current) => ({
                                  ...current,
                                  [project.project_id]: !healthExpanded,
                                }))
                              }
                            >
                              {healthExpanded
                                ? t("auth.projects.healthToggleHide")
                                : t("auth.projects.healthToggleShow")}
                            </Button>
                          )}
                        </div>
                      </td>
                      <td className="px-4 py-3 text-right whitespace-nowrap">
                        <div className="inline-flex items-center gap-2">
                          <Button
                            variant="secondary"
                            size="sm"
                            data-testid={`inspect-project-${project.project_id}`}
                            disabled={!canInspect}
                            onClick={() => void inspectProject(project)}
                          >
                            {inspectingId === project.project_id
                              ? t("auth.projects.inspecting")
                              : t("auth.projects.inspectButton")}
                          </Button>
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={!canRebind}
                            onClick={() => void rebind(project, selectedWorkerId)}
                          >
                            {rebindingId === project.project_id
                              ? t("auth.projects.rebinding")
                              : t("auth.projects.rebindButton")}
                          </Button>
                        </div>
                      </td>
                    </tr>
                    {healthExpanded && findings.length > 0 && (
                      <tr
                        data-testid={`project-health-details-${project.project_id}`}
                        className="bg-canvas/60"
                      >
                        <td colSpan={6} className="px-4 py-3">
                          <ul className="space-y-1.5 m-0 p-0 list-none text-xs">
                            {findings.map((finding, idx) => (
                              <li
                                key={`${finding.code}-${idx}`}
                                data-testid={`project-health-finding-${finding.code}`}
                                className="space-y-1 rounded-md border border-border-subtle bg-canvas p-2"
                              >
                                <div className="flex flex-wrap items-center gap-2">
                                  <Badge tone={finding.severity === "warning" ? "warning" : "info"}>
                                    {finding.severity}
                                  </Badge>
                                  <Badge tone="neutral">
                                    {t(`spec.stage1.healthCodes.${finding.code}`, {
                                      defaultValue: finding.code,
                                    })}
                                  </Badge>
                                  <span className="font-medium text-ink">{finding.summary}</span>
                                </div>
                                {finding.path !== undefined && finding.path !== null && (
                                  <code className="font-mono-tabular block text-[11px] text-ink-muted">
                                    {finding.path}
                                  </code>
                                )}
                                {finding.detail !== undefined && finding.detail !== null && (
                                  <p className="whitespace-pre-line text-ink-secondary m-0">
                                    {finding.detail}
                                  </p>
                                )}
                              </li>
                            ))}
                          </ul>
                        </td>
                      </tr>
                    )}
                    </Fragment>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>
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
