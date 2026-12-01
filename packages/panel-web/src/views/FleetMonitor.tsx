/**
 * The Agent Fleet Monitor: every agent running on the Work PC, and the live controls that steer or
 * stop managed sessions.
 *
 * `docs/specs/m5-panel-web.md` §Solution §5 and `GLOSSARY.md` §1 name the two populations this view
 * must never blur:
 *
 * * **`ManagedAgentSession`** — a process `panel-worker` spawned with `PANEL_SESSION_ID` injected,
 *   confined to one role profile and one Git worktree. It is the Worker's to abort, and it is where a
 *   Commander's mid-flight feedback belongs. Its heartbeats arrive as `agent_telemetry` frames
 *   (`AgentHeartbeatEvent.managed == true`).
 * * **`UnmanagedAgentSession`** — an interactive `pi` the developer started by hand, observed
 *   passively through the L1 `pi-panel-bridge` reporting to `/ipc/v1/unmanaged/heartbeat`
 *   (`managed == false`). The console shows it (including its `<cwd>` when reported) and offers no
 *   controls: it is the developer's own shell.
 *
 * # The binding, and where it comes from
 *
 * A heartbeat carries a `session_id` and nothing else about its work, so the view binds a session to
 * its ticket or its Stage 2 round through the *open* `AttentionCard` that names it
 * (`AttentionCard.answer_to.session_id` — the Agent Ask Identity, `GLOSSARY.md` §5). That is the
 * Hub's own record of which session is waiting on the Commander, and it is enough to label a row
 * `Managed · Worktree T1` or `Managed · Stage 2 round 2`. A session with no open ask is simply
 * `Managed`: nothing claims a binding it cannot prove.
 *
 * # Live controls & environment warnings (ADR-0008 §3–5)
 *
 * * **Feedback and abort.** Managed rows wire `Inject Feedback` (`POST /api/v1/sessions/{id}/feedback`)
 *   and two-step confirmed `Abort Session` (`POST /api/v1/sessions/{id}/abort`) via `onInjectFeedback`
 *   / `onAbortSession` (or `client`), surfacing explicit status/error feedback.
 * * **WSL `/mnt/*` warnings.** Rendered prominently whenever `state.workerWarnings` (streamed over
 *   `worker_warning` SSE frames) or the `warnings` prop carries a `wsl_mnt_9p_path` warning for a
 *   `/mnt/<drive>` path.
 */
import { useState } from "react";
import type { ReactElement } from "react";

import type { AgentHeartbeatEvent, PanelClient } from "../api/client";
import type { PanelState } from "../api/sse_store";
import { selectAgentFleet, selectOpenCards } from "../api/sse_store";
import { formatHeartbeatAge, messageOf } from "../lib/format";
import { useAgeTick } from "../lib/use_age_tick";

/**
 * A local environment warning reported by the Work PC daemon (`WslMountWarningEvent`).
 */
export interface EnvWarning {
  /** Stable warning code ([`WSL_MNT_WARNING_CODE`]). */
  code: string;
  /** The path that triggered the warning. */
  repo_path: string;
  /** The mount root the path lives under, e.g. `/mnt/c`. */
  mount_root: string;
  /** The single-letter Windows drive the mount root names. */
  drive_letter: string;
  /** True when `/proc/version` identifies a WSL kernel, i.e. this really is the 9P path. */
  wsl_kernel: boolean;
  /** Human-readable description of the performance and locking risk. */
  message: string;
  /** What the Commander should do about it. */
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
}

/** The fleet monitor. */
export function FleetMonitor({
  state,
  client,
  now = () => Date.now(),
  onInjectFeedback,
  onAbortSession,
  warnings = [],
}: FleetMonitorProps): ReactElement {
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
    <section className="fleet-monitor" aria-labelledby="fleet-title">
      <h2 id="fleet-title">Agent fleet</h2>

      <WslWarnings warnings={allWarnings} />

      {fleet.length === 0 ? (
        <p>No agent session is reporting.</p>
      ) : (
        <>
          <h3>Managed sessions</h3>
          <table data-testid="managed-sessions">
            <thead>
              <tr>
                <th scope="col">PANEL_SESSION_ID</th>
                <th scope="col">Work</th>
                <th scope="col">State</th>
                <th scope="col">Tool</th>
                <th scope="col">Last heartbeat</th>
                <th scope="col">Actions</th>
              </tr>
            </thead>
            <tbody>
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
          {managed.length === 0 && <p>No managed session is running.</p>}

          <h3>Unmanaged terminal sessions</h3>
          <p className="fleet-hint">
            Manual terminal sessions are reported by the L1 bridge through{" "}
            <code>/ipc/v1/unmanaged/heartbeat</code>; the console observes them and never controls
            them.
          </p>
          <table data-testid="unmanaged-sessions">
            <thead>
              <tr>
                <th scope="col">Session</th>
                <th scope="col">State</th>
                <th scope="col">Tool</th>
                <th scope="col">Last heartbeat</th>
              </tr>
            </thead>
            <tbody>
              {unmanaged.map((session) => (
                <tr key={session.session_id} data-testid={`session-${session.session_id}`}>
                  <td>
                    <code>{session.session_id}</code>{" "}
                    <span className="session-tag" data-testid="session-tag">
                      {unmanagedSessionTag(session.cwd)}
                    </span>
                  </td>
                  <td>{session.state}</td>
                  <td>{session.active_tool ?? "—"}</td>
                  <td data-testid={`session-age-${session.session_id}`}>
                    {formatHeartbeatAge(session.reported_at_ms, nowMs)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          {unmanaged.length === 0 && <p>No manual terminal session is running.</p>}
        </>
      )}

      {!actionable && (
        <p className="fleet-actions-unavailable" data-testid="fleet-actions-unavailable">
          Feedback and abort controls are unavailable until the console is connected to a Hub
          session route.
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

/** Deduplicate warnings from the live store and any explicit prop override. */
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
  const [composing, setComposing] = useState(false);
  const [feedback, setFeedback] = useState("");
  const [sendingFeedback, setSendingFeedback] = useState(false);
  const [confirmingAbort, setConfirmingAbort] = useState(false);
  const [aborting, setAborting] = useState(false);
  const [status, setStatus] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const target: FleetSessionTarget = { session_id: session.session_id, managed: true };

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
      setStatus(`Feedback sent to ${session.session_id}.`);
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
      setStatus(`Abort requested for ${session.session_id}.`);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setAborting(false);
    }
  }

  return (
    <tr data-testid={`session-${session.session_id}`}>
      <td data-testid="panel-session-id">
        <code>{session.session_id}</code>{" "}
        <span className="session-tag" data-testid="session-tag">
          {binding === undefined ? "Managed" : `Managed · ${binding.tag}`}
        </span>
      </td>
      <td data-testid="session-binding">{binding?.work ?? "—"}</td>
      <td>{session.state}</td>
      <td>{session.active_tool ?? "—"}</td>
      <td data-testid={`session-age-${session.session_id}`}>
        {formatHeartbeatAge(session.reported_at_ms, nowMs)}
      </td>
      <td>
        <div className="fleet-row-actions">
          <button
            type="button"
            disabled={onInjectFeedback === undefined || sendingFeedback || aborting}
            onClick={() => {
              setComposing((open) => !open);
              setError(null);
            }}
          >
            Inject Feedback
          </button>
          {confirmingAbort ? (
            <span className="confirm" data-testid={`abort-confirm-${session.session_id}`}>
              Abort <code>{session.session_id}</code>?
              <button
                type="button"
                disabled={aborting}
                onClick={() => void confirmAbort()}
              >
                {aborting ? "Aborting…" : "Confirm abort"}
              </button>
              <button
                type="button"
                disabled={aborting}
                onClick={() => setConfirmingAbort(false)}
              >
                Cancel
              </button>
            </span>
          ) : (
            <button
              type="button"
              disabled={onAbortSession === undefined || sendingFeedback || aborting}
              onClick={() => {
                setConfirmingAbort(true);
                setError(null);
              }}
            >
              Abort Session
            </button>
          )}
        </div>
        {composing && (
          <div className="feedback">
            <label htmlFor={`feedback-${session.session_id}`}>
              Feedback for {session.session_id}
            </label>
            <textarea
              id={`feedback-${session.session_id}`}
              value={feedback}
              disabled={sendingFeedback}
              onChange={(event) => setFeedback(event.target.value)}
            />
            <div className="feedback-actions">
              <button
                type="button"
                disabled={onInjectFeedback === undefined || sendingFeedback || feedback.trim() === ""}
                onClick={() => void send()}
              >
                {sendingFeedback ? "Sending…" : "Send feedback"}
              </button>
              <button
                type="button"
                disabled={sendingFeedback}
                onClick={() => setComposing(false)}
              >
                Cancel
              </button>
            </div>
          </div>
        )}
        {status !== null && (
          <p role="status" className="fleet-row-status" data-testid={`session-status-${session.session_id}`}>
            {status}
          </p>
        )}
        {error !== null && (
          <p role="alert" data-testid={`session-error-${session.session_id}`}>
            {error}
          </p>
        )}
      </td>
    </tr>
  );
}

/**
 * The banner that matters: a repository sitting on a WSL 9P mount.
 *
 * A warning is rendered when the daemon labelled it with its own code *and* the path has the
 * `/mnt/<drive>` shape the daemon's guard checks (`worktree_mgr::is_wsl_mnt_path`): a `worker_warning`
 * carrying some future code for a native path must not light this banner. The daemon's `message` and
 * `remediation` are shown verbatim — the console does not paraphrase a diagnosis it did not make.
 */
function WslWarnings({ warnings }: { warnings: readonly EnvWarning[] }): ReactElement | null {
  const mounts = warnings.filter(
    (warning) => warning.code === WSL_MNT_WARNING_CODE && isWslMntPath(warning.repo_path),
  );
  if (mounts.length === 0) return null;

  return (
    <div role="alert" className="wsl-warning" data-testid="wsl-warning">
      <strong>Slow WSL mount detected.</strong>
      {mounts.map((warning) => (
        <p key={`${warning.code}-${warning.repo_path}`} data-testid={`wsl-warning-${warning.repo_path}`}>
          <code>{warning.repo_path}</code> is on the Windows volume mounted at{" "}
          <code>{warning.mount_root}</code> ({warning.drive_letter}:) — a 9P filesystem.{" "}
          {warning.message} {warning.remediation}
        </p>
      ))}
    </div>
  );
}

/** The daemon's code for a repository on a `/mnt/<drive>` mount. */
export const WSL_MNT_WARNING_CODE = "wsl_mnt_9p_path";

/**
 * Whether `path` lives on a WSL drive mount: exactly one ASCII lowercase drive letter after `/mnt`,
 * the only shape WSL drive mounts take (`panel-worker::worktree_mgr::is_wsl_mnt_path`).
 */
export function isWslMntPath(path: string): boolean {
  return mountRootOf(path) !== null;
}

/** The `/mnt/<letter>` root `path` lives under, or `null`. */
function mountRootOf(path: string): string | null {
  const match = /^\/mnt\/([a-z])(\/|$)/.exec(path);
  return match === null ? null : `/mnt/${match[1]}`;
}

/**
 * The label a managed session's row shows, and the work it names.
 *
 * `tag` is the glossary's vocabulary (`Managed · Worktree T1` / `Managed · Stage 2 round 2`); `work`
 * is the same binding in the Work column, so the row reads without the legend.
 */
export interface SessionBinding {
  tag: string;
  work: string;
}

/**
 * Bind each reporting session to the work it is waiting on, through the open card that names it.
 *
 * `AttentionCard.answer_to` is the Agent Ask Identity (`GLOSSARY.md` §5): the Hub stores which
 * session asked, so an open card is proof of the ticket or the Stage 2 round the session is on. When
 * a session has several open asks the oldest wins, and a session with none is left unbound rather
 * than guessed at. The cards are `selectOpenCards(state)`'s, so "open" means here exactly what it
 * means in the Attention Inbox rather than a second definition kept in step by hand.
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
