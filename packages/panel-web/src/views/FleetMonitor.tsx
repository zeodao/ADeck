/**
 * The Agent Fleet Monitor: live telemetry across `ManagedAgentSession` and `UnmanagedAgentSession`
 * populations, WSL `/mnt/*` 9P alerts, inline feedback steering, and `<dialog>`-confirmed abort.
 *
 * @see docs/specs/m5-panel-web.md §Solution §5
 * @see docs/specs/panel-web-ui-redesign.md §6.5
 */
import "../i18n";
import {
  Activity,
  MessageSquarePlus,
  OctagonX,
  Shield,
  Terminal,
} from "lucide-react";
import { useState } from "react";
import type { FormEvent, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AgentHeartbeatEvent, PanelClient } from "../api/client";
import type { PanelState } from "../api/sse_store";
import { selectAgentFleet, selectOpenCards } from "../api/sse_store";
import {
  AlertBanner,
  Badge,
  Button,
  Card,
  ConfirmDialog,
  EmptyState,
  HeadingTooltip,
  StatusDot,
  type StatusDotTone,
} from "../components/ui";
import { formatHeartbeatAge, messageOf } from "../lib/format";
import { agentRunStateLabel, agentRuntimeLabel } from "../lib/enum_labels";
import { useAgeTick } from "../lib/use_age_tick";

/** A local environment warning reported by the Work PC daemon (`WslMountWarningEvent`). */
export interface EnvWarning {
  code: string;
  repo_path: string;
  mount_root: string;
  drive_letter: string;
  wsl_kernel: boolean;
  message: string;
  remediation: string;
}

/** Which session an action addresses. */
export interface FleetSessionTarget {
  session_id: string;
  managed: boolean;
}

/** What the fleet monitor needs. */
export interface FleetMonitorProps {
  /** The live store snapshot; the fleet itself is `agentFleetById`. */
  state: PanelState;
  /** Optional REST client fallback when callback handlers are not passed directly. */
  client?: PanelClient;
  /** Clock for the heartbeat ages, injected so a test reads a fixed "now". */
  now?: () => number;
  /** Send feedback into a managed session (`POST /api/v1/sessions/{session_id}/feedback`). */
  onInjectFeedback?: (target: FleetSessionTarget, feedback: string) => void | Promise<void>;
  /** Abort a managed session (`POST /api/v1/sessions/{session_id}/abort`). */
  onAbortSession?: (target: FleetSessionTarget) => void | Promise<void>;
  /** Extra environment warnings merged with `state.workerWarnings`. */
  warnings?: readonly EnvWarning[];
  /** Session ID to highlight when navigated from an inbox card (`#/fleet?session=...`). */
  highlightSessionId?: string | null;
}

function heartbeatDotVisual(state: string): { tone: StatusDotTone; pulse: boolean } {
  if (state === "running") return { tone: "success", pulse: true };
  if (state === "idle") return { tone: "info", pulse: false };
  if (state === "awaiting_human") return { tone: "warning", pulse: true };
  if (state === "failed" || state === "aborted") return { tone: "danger", pulse: false };
  return { tone: "neutral", pulse: false };
}

/** The fleet monitor. */
export function FleetMonitor({
  state,
  client,
  now = () => Date.now(),
  onInjectFeedback,
  onAbortSession,
  warnings = [],
  highlightSessionId = null,
}: FleetMonitorProps): ReactElement {
  const { t } = useTranslation();
  useAgeTick();

  const nowMs = now();
  const fleet = selectAgentFleet(state);
  const managed = fleet.filter((session) => session.managed);
  const unmanaged = fleet.filter((session) => !session.managed);
  const bindings = sessionBindings(state);

  const injectHandler =
    onInjectFeedback ??
    (client === undefined
      ? undefined
      : async (target: FleetSessionTarget, feedback: string): Promise<void> => {
          await client.injectSessionFeedback(target.session_id, feedback);
        });
  const abortHandler =
    onAbortSession ??
    (client === undefined
      ? undefined
      : async (target: FleetSessionTarget): Promise<void> => {
          await client.abortSession(target.session_id);
        });

  const actionable = injectHandler !== undefined || abortHandler !== undefined;
  const allWarnings = mergeWarnings(state.workerWarnings, warnings);

  return (
    <section className="space-y-5" aria-labelledby="fleet-title">
      <header className="space-y-1">
        <div className="flex items-center gap-2">
          <Activity className="size-5 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <HeadingTooltip content={t("fleet.subtitle")}>
            <h1 id="fleet-title" className="text-xl font-semibold tracking-tight text-ink m-0">
              {t("fleet.title")}
            </h1>
          </HeadingTooltip>
          {fleet.length > 0 && (
            <Badge tone="accent" mono>
              {fleet.length}
            </Badge>
          )}
        </div>
      </header>

      <WslWarnings warnings={allWarnings} />

      {fleet.length === 0 ? (
        <EmptyState
          icon={<Activity className="size-5" strokeWidth={1.75} aria-hidden="true" />}
          description={t("fleet.empty")}
        />
      ) : (
        <div className="space-y-5">
          {/* Managed Sessions */}
          <Card className="p-0 overflow-hidden border-accent-border/70">
            <div className="flex items-center justify-between gap-2 border-b border-border-subtle bg-elevated/70 px-4 py-3">
              <div className="flex items-center gap-2">
                <Shield className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                <h3 className="text-sm font-semibold text-ink m-0">{t("fleet.managedHeading")}</h3>
              </div>
              <Badge tone="accent" mono>
                {managed.length}
              </Badge>
            </div>

            <div className="overflow-x-auto">
              <table
                className="w-full border-collapse text-left text-sm"
                data-testid="managed-sessions"
              >
                <thead>
                  <tr className="border-b border-border-subtle bg-subtle/60 text-xs font-semibold text-ink-secondary">
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colSessionId")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colWork")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colState")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colTool")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colLastHeartbeat")}
                    </th>
                    <th scope="col" className="px-4 py-2.5 text-right">
                      {t("fleet.colActions")}
                    </th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border-subtle">
                  {managed.map((session) => (
                    <ManagedSessionRow
                      key={session.session_id}
                      session={session}
                      binding={bindings[session.session_id]}
                      nowMs={nowMs}
                      {...(injectHandler === undefined ? {} : { onInjectFeedback: injectHandler })}
                      {...(abortHandler === undefined ? {} : { onAbortSession: abortHandler })}
                    />
                  ))}
                </tbody>
              </table>
            </div>
            {managed.length === 0 && (
              <p className="px-4 py-5 text-center text-xs text-ink-muted m-0">
                {t("fleet.noManaged")}
              </p>
            )}
          </Card>

          {/* Unmanaged Terminal Sessions */}
          <Card className="p-0 overflow-hidden">
            <div className="space-y-1 border-b border-border-subtle bg-elevated/60 px-4 py-3">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <Terminal
                    className="size-4 text-ink-secondary"
                    strokeWidth={1.75}
                    aria-hidden="true"
                  />
                  <HeadingTooltip
                    content={
                      <>
                        {t("fleet.unmanagedHintPrefix")}{" "}
                        <code className="font-mono-tabular text-ink">/ipc/v1/unmanaged/heartbeat</code>
                        {t("fleet.unmanagedHintSuffix")}
                      </>
                    }
                  >
                    <h3 className="text-sm font-semibold text-ink m-0">
                      {t("fleet.unmanagedHeading")}
                    </h3>
                  </HeadingTooltip>
                </div>
                <Badge tone="neutral" mono>
                  {unmanaged.length}
                </Badge>
              </div>
            </div>

            <div className="overflow-x-auto">
              <table
                className="w-full border-collapse text-left text-sm"
                data-testid="unmanaged-sessions"
              >
                <thead>
                  <tr className="border-b border-border-subtle bg-subtle/60 text-xs font-semibold text-ink-secondary">
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colSession")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colState")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colTool")}
                    </th>
                    <th scope="col" className="px-4 py-2.5">
                      {t("fleet.colLastHeartbeat")}
                    </th>
                    <th scope="col" className="px-4 py-2.5 text-right">
                      {t("fleet.colActions")}
                    </th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border-subtle">
                  {unmanaged.map((session) => (
                    <UnmanagedSessionRow
                      key={session.session_id}
                      session={session}
                      nowMs={nowMs}
                      highlighted={highlightSessionId === session.session_id}
                      onInjectFeedback={onInjectFeedback}
                    />
                  ))}
                </tbody>
              </table>
            </div>
            {unmanaged.length === 0 && (
              <p className="px-4 py-5 text-center text-xs text-ink-muted m-0">
                {t("fleet.noUnmanaged")}
              </p>
            )}
          </Card>
        </div>
      )}

      {!actionable && (
        <p
          className="text-xs text-ink-muted m-0"
          data-testid="fleet-actions-unavailable"
        >
          {t("fleet.actionsUnavailable")}
        </p>
      )}
    </section>
  );
}

/** Format the unmanaged session badge, appending `<cwd>` whenever reported. */
export function unmanagedSessionTag(cwd: string | null | undefined): string {
  const trimmed = cwd?.trim();
  return trimmed !== undefined && trimmed !== ""
    ? `Unmanaged · Terminal ${trimmed}`
    : "Unmanaged · Terminal";
}

function mergeWarnings(
  fromState: readonly EnvWarning[],
  fromProp: readonly EnvWarning[],
): EnvWarning[] {
  const seen = new Set<string>();
  const merged: EnvWarning[] = [];
  for (const warning of [...fromState, ...fromProp]) {
    const key = `${warning.code}:${warning.repo_path}`;
    if (seen.has(key)) continue;
    seen.add(key);
    merged.push(warning);
  }
  return merged;
}

/** One unmanaged terminal session row; enables remote user message sending for `pi` only. */
function UnmanagedSessionRow({
  session,
  nowMs,
  highlighted,
  onInjectFeedback,
}: {
  session: AgentHeartbeatEvent;
  nowMs: number;
  highlighted: boolean;
  onInjectFeedback?: ((target: FleetSessionTarget, feedback: string) => void | Promise<void>) | undefined;
}): ReactElement {
  const { t } = useTranslation();
  const [composing, setComposing] = useState(false);
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [status, setStatus] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const isPi = session.agent_kind === "pi";
  const dot = heartbeatDotVisual(session.state);
  const toolElapsedMs =
    session.active_tool && session.tool_started_at_ms
      ? Math.max(0, nowMs - session.tool_started_at_ms)
      : null;
  const isLongTool = toolElapsedMs !== null && toolElapsedMs >= 3_600_000;
  const toolElapsedText =
    toolElapsedMs !== null ? `${Math.floor(toolElapsedMs / 60_000)}m` : null;

  async function submitMessage(event: FormEvent): Promise<void> {
    event.preventDefault();
    const message = draft.trim();
    if (!isPi || message === "" || onInjectFeedback === undefined) return;
    setSending(true);
    setStatus(null);
    setError(null);
    try {
      await onInjectFeedback({ session_id: session.session_id, managed: false }, message);
      setDraft("");
      setComposing(false);
      setStatus(t("fleet.feedbackSent", { sessionId: session.session_id }));
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSending(false);
    }
  }

  return (
    <tr
      data-testid={`session-${session.session_id}`}
      data-highlighted={highlighted ? "true" : "false"}
      className={`hover:bg-subtle/60 align-top ${highlighted ? "bg-accent-soft/40 ring-2 ring-inset ring-accent/50" : ""}`}
    >
      <td className="px-4 py-3">
        <div className="flex flex-wrap items-center gap-2">
          <code className="font-mono-tabular rounded border border-border-subtle bg-subtle px-1.5 py-0.5 text-xs text-ink">
            {session.session_id}
          </code>
          {session.agent_kind && (
            <Badge tone="accent" data-testid={`session-runtime-${session.session_id}`}>
              {agentRuntimeLabel(session.agent_kind, t)}
            </Badge>
          )}
          {session.session_label && (
            <Badge tone="neutral" data-testid={`session-label-${session.session_id}`}>
              {session.session_label}
            </Badge>
          )}
          <Badge tone="neutral" data-testid="session-tag">
            <Terminal className="size-3" strokeWidth={1.75} aria-hidden="true" />
            <span>{unmanagedSessionTag(session.cwd)}</span>
          </Badge>
        </div>
      </td>
      <td className="px-4 py-3">
        <span className="inline-flex items-center gap-1.5 text-xs text-ink">
          <StatusDot tone={dot.tone} pulse={dot.pulse} />
          <span className="font-mono-tabular">{agentRunStateLabel(session.state, t)}</span>
        </span>
      </td>
      <td className="font-mono-tabular px-4 py-3 text-xs text-ink-secondary">
        <div className="flex flex-wrap items-center gap-1.5">
          <span>{session.active_tool ?? "—"}</span>
          {toolElapsedText !== null && (
            <Badge
              tone={isLongTool ? "warning" : "neutral"}
              mono
              data-testid={`session-tool-elapsed-${session.session_id}`}
            >
              {isLongTool
                ? t("fleet.longToolElapsed", { elapsed: toolElapsedText })
                : toolElapsedText}
            </Badge>
          )}
        </div>
      </td>
      <td
        className="font-mono-tabular px-4 py-3 text-xs text-ink-secondary whitespace-nowrap"
        data-testid={`session-age-${session.session_id}`}
      >
        {formatHeartbeatAge(session.reported_at_ms, nowMs)}
      </td>
      <td className="px-4 py-3 text-right space-y-2">
        {isPi ? (
          <>
            <div className="flex flex-wrap items-center justify-end gap-2">
              <Button
                variant="secondary"
                size="sm"
                disabled={onInjectFeedback === undefined || sending}
                data-testid={`unmanaged-send-message-${session.session_id}`}
                onClick={() => {
                  setComposing((open) => !open);
                  setError(null);
                }}
              >
                <MessageSquarePlus className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("fleet.unmanagedPiSendMessage")}</span>
              </Button>
            </div>
            {composing && (
              <form onSubmit={submitMessage} className="space-y-2 text-left">
                <label className="block space-y-1">
                  <span className="text-xs font-medium text-ink-secondary">
                    {t("fleet.feedbackFor", { sessionId: session.session_id })}
                  </span>
                  <textarea
                    rows={2}
                    value={draft}
                    onChange={(event) => setDraft(event.target.value)}
                    disabled={sending}
                    className="w-full rounded-sm border border-border-subtle bg-subtle px-2.5 py-1.5 text-sm text-ink placeholder:text-ink-muted focus:border-accent focus:outline-none"
                  />
                </label>
                <div className="flex justify-end gap-2">
                  <Button
                    type="submit"
                    variant="primary"
                    size="sm"
                    disabled={sending || draft.trim() === ""}
                    aria-busy={sending}
                  >
                    {sending ? t("fleet.sendingFeedback") : t("fleet.sendFeedback")}
                  </Button>
                </div>
              </form>
            )}
          </>
        ) : (
          <span className="text-xs text-ink-muted">—</span>
        )}
        {status !== null && (
          <p role="status" className="text-xs text-success m-0">
            {status}
          </p>
        )}
        {error !== null && (
          <p role="alert" className="text-xs text-danger m-0">
            {error}
          </p>
        )}
      </td>
    </tr>
  );
}

/** One managed session: its `PANEL_SESSION_ID`, the work it is bound to, and its two controls. */
function ManagedSessionRow({
  session,
  binding,
  nowMs,
  onInjectFeedback,
  onAbortSession,
}: {
  session: AgentHeartbeatEvent;
  binding: SessionBinding | undefined;
  nowMs: number;
  onInjectFeedback?: (target: FleetSessionTarget, feedback: string) => void | Promise<void>;
  onAbortSession?: (target: FleetSessionTarget) => void | Promise<void>;
}): ReactElement {
  const { t } = useTranslation();
  const [composing, setComposing] = useState(false);
  const [feedback, setFeedback] = useState("");
  const [sendingFeedback, setSendingFeedback] = useState(false);
  const [confirmingAbort, setConfirmingAbort] = useState(false);
  const [aborting, setAborting] = useState(false);
  const [status, setStatus] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const target: FleetSessionTarget = { session_id: session.session_id, managed: true };
  const dot = heartbeatDotVisual(session.state);

  async function send(): Promise<void> {
    if (onInjectFeedback === undefined) return;
    const message = feedback.trim();
    if (message === "") return;
    setSendingFeedback(true);
    setStatus(null);
    setError(null);
    try {
      await onInjectFeedback(target, message);
      setFeedback("");
      setComposing(false);
      setStatus(t("fleet.feedbackSent", { sessionId: session.session_id }));
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSendingFeedback(false);
    }
  }

  async function confirmAbort(): Promise<void> {
    if (onAbortSession === undefined) return;
    setAborting(true);
    setStatus(null);
    setError(null);
    try {
      await onAbortSession(target);
      setConfirmingAbort(false);
      setStatus(t("fleet.abortRequested", { sessionId: session.session_id }));
    } catch (failure) {
      setConfirmingAbort(false);
      setError(messageOf(failure));
    } finally {
      setAborting(false);
    }
  }

  return (
    <tr data-testid={`session-${session.session_id}`} className="hover:bg-subtle/60 align-top">
      <td className="px-4 py-3" data-testid="panel-session-id">
        <div className="flex flex-wrap items-center gap-2">
          <code className="font-mono-tabular rounded border border-border-subtle bg-subtle px-1.5 py-0.5 text-xs text-ink">
            {session.session_id}
          </code>
          <Badge tone="accent" data-testid="session-tag">
            <Shield className="size-3" strokeWidth={1.75} aria-hidden="true" />
            <span>
              {binding === undefined
                ? t("fleet.managedTag")
                : t("fleet.managedWithBinding", { tag: binding.tag })}
            </span>
          </Badge>
        </div>
      </td>
      <td className="px-4 py-3 text-xs font-medium text-ink" data-testid="session-binding">
        {binding?.work ?? "—"}
      </td>
      <td className="px-4 py-3">
        <span className="inline-flex items-center gap-1.5 text-xs text-ink">
          <StatusDot tone={dot.tone} pulse={dot.pulse} />
          <span className="font-mono-tabular">{session.state}</span>
        </span>
      </td>
      <td className="font-mono-tabular px-4 py-3 text-xs text-ink-secondary">
        {session.active_tool ?? "—"}
      </td>
      <td
        className="font-mono-tabular px-4 py-3 text-xs text-ink-secondary whitespace-nowrap"
        data-testid={`session-age-${session.session_id}`}
      >
        {formatHeartbeatAge(session.reported_at_ms, nowMs)}
      </td>
      <td className="px-4 py-3 text-right space-y-2">
        <div className="flex flex-wrap items-center justify-end gap-2">
          <Button
            variant="secondary"
            size="sm"
            disabled={onInjectFeedback === undefined || sendingFeedback || aborting}
            onClick={() => {
              setComposing((open) => !open);
              setError(null);
            }}
          >
            <MessageSquarePlus className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("fleet.injectFeedback")}</span>
          </Button>
          <Button
            variant="danger"
            size="sm"
            disabled={onAbortSession === undefined || sendingFeedback || aborting}
            onClick={() => {
              setConfirmingAbort(true);
              setError(null);
            }}
          >
            <OctagonX className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("fleet.abortSession")}</span>
          </Button>
        </div>

        {confirmingAbort && (
          <ConfirmDialog
            open
            title={t("fleet.abortConfirmTitle")}
            description={
              <span>
                {t("fleet.abortConfirmPrompt", { sessionId: session.session_id })}
              </span>
            }
            confirmLabel={aborting ? t("fleet.aborting") : t("fleet.confirmAbort")}
            cancelLabel={t("common.cancel")}
            destructive
            busy={aborting}
            testId={`abort-confirm-${session.session_id}`}
            onConfirm={() => void confirmAbort()}
            onCancel={() => setConfirmingAbort(false)}
          />
        )}

        {composing && (
          <div className="rounded-sm border border-border-subtle bg-subtle/80 p-3 text-left space-y-2">
            <label
              htmlFor={`feedback-${session.session_id}`}
              className="block text-xs font-medium text-ink-secondary"
            >
              {t("fleet.feedbackFor", { sessionId: session.session_id })}
            </label>
            <textarea
              id={`feedback-${session.session_id}`}
              rows={2}
              value={feedback}
              disabled={sendingFeedback}
              onChange={(event) => setFeedback(event.target.value)}
              className="w-full rounded-sm border border-border-subtle bg-canvas px-2.5 py-1.5 text-xs text-ink focus-visible:border-accent"
            />
            <div className="flex items-center justify-end gap-2">
              <Button
                variant="secondary"
                size="sm"
                disabled={sendingFeedback}
                onClick={() => setComposing(false)}
              >
                {t("common.cancel")}
              </Button>
              <Button
                variant="primary"
                size="sm"
                disabled={
                  onInjectFeedback === undefined || sendingFeedback || feedback.trim() === ""
                }
                onClick={() => void send()}
              >
                {sendingFeedback ? t("fleet.sendingFeedback") : t("fleet.sendFeedback")}
              </Button>
            </div>
          </div>
        )}

        {status !== null && (
          <p
            role="status"
            className="text-xs font-medium text-success m-0"
            data-testid={`session-status-${session.session_id}`}
          >
            {status}
          </p>
        )}
        {error !== null && (
          <p
            role="alert"
            className="text-xs font-medium text-danger m-0"
            data-testid={`session-error-${session.session_id}`}
          >
            {error}
          </p>
        )}
      </td>
    </tr>
  );
}

/**
 * The banner that matters: a repository sitting on a WSL 9P mount.
 */
function WslWarnings({ warnings }: { warnings: readonly EnvWarning[] }): ReactElement | null {
  const { t } = useTranslation();
  const mounts = warnings.filter(
    (warning) => warning.code === WSL_MNT_WARNING_CODE && isWslMntPath(warning.repo_path),
  );
  if (mounts.length === 0) return null;

  return (
    <AlertBanner
      tone="warning"
      liveRole="alert"
      data-testid="wsl-warning"
      title={t("fleet.wslBannerTitle")}
    >
      <div className="space-y-1.5 text-xs text-ink-secondary">
        {mounts.map((warning) => (
          <p
            key={`${warning.code}-${warning.repo_path}`}
            data-testid={`wsl-warning-${warning.repo_path}`}
            className="m-0 leading-relaxed"
          >
            <code className="font-mono-tabular rounded border border-warning-border bg-canvas px-1.5 py-0.5 text-ink">
              {warning.repo_path}
            </code>{" "}
            {t("fleet.wslMountDetail")}{" "}
            <code className="font-mono-tabular rounded border border-warning-border bg-canvas px-1.5 py-0.5 text-ink">
              {warning.mount_root}
            </code>{" "}
            ({warning.drive_letter}:) {t("fleet.wsl9pSuffix")} {warning.message}{" "}
            {warning.remediation}
          </p>
        ))}
      </div>
    </AlertBanner>
  );
}

/** The daemon's code for a repository on a `/mnt/<drive>` mount. */
export const WSL_MNT_WARNING_CODE = "wsl_mnt_9p_path";

/** Whether `path` lives on a WSL drive mount (`/mnt/<drive>`). */
export function isWslMntPath(path: string): boolean {
  return mountRootOf(path) !== null;
}

function mountRootOf(path: string): string | null {
  const match = /^\/mnt\/([a-z])(\/|$)/.exec(path);
  return match === null ? null : `/mnt/${match[1]}`;
}

export interface SessionBinding {
  tag: string;
  work: string;
}

/**
 * Bind each reporting session to the work it is waiting on, through the open card that names it.
 */
export function sessionBindings(state: PanelState): Record<string, SessionBinding> {
  const bindings: Record<string, SessionBinding> = {};
  const cards = selectOpenCards(state).sort((a, b) => a.created_at_ms - b.created_at_ms);
  for (const card of cards) {
    const sessionId = card.answer_to?.session_id;
    if (sessionId === undefined || bindings[sessionId] !== undefined) continue;
    if (card.ticket_id != null && card.ticket_id !== "") {
      bindings[sessionId] = { tag: `Worktree ${card.ticket_id}`, work: `Ticket ${card.ticket_id}` };
    } else if (card.proposal_round != null) {
      const work = `Stage 2 round ${card.proposal_round}`;
      bindings[sessionId] = { tag: work, work };
    }
  }
  return bindings;
}
