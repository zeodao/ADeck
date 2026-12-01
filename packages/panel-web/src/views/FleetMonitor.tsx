/**
 * The Agent Fleet Monitor: every agent running on the Work PC, and the two controls that matter.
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
 *   (`managed == false`). The console shows it and offers no controls: it is the developer's own
 *   shell.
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
 * "Open" is [`selectOpenCards`]'s answer, not this view's: the binding reads the same selector the
 * Attention Inbox renders, so a card that is not waiting for the Commander cannot bind a row here
 * while being absent there.
 *
 * # Two inputs with no channel yet
 *
 * * **Feedback and abort.** The Hub's console island has no route for either — its worker-facing
 *   surface (`/api/v1/worker/*`) is where `HubCommand::AbortSession` leaves from, and `panel-hub`
 *   currently enqueues it from a `ReconcileSnapshot`, never from the console. The view therefore
 *   takes `onInjectFeedback` / `onAbortSession` as its seams, and says so in the UI when the shell
 *   has no transport to give them rather than pretending a click went somewhere. Ticket 19 AC3 asks
 *   for both controls, so they stay on screen disabled; `docs/adr/0008` decision 4 is the record of
 *   the missing M2 route.
 * * **The WSL `/mnt/*` warning.** `worktree_mgr::WslMountWarning` is a Worker-local struct with no
 *   `WorkerEvent` variant (`crates/panel-worker/src/worktree_mgr.rs`), so nothing carries it to the
 *   console: the daemon writes it as a JSON log line, and this view takes it as the `warnings` input
 *   for the day a `worker_warning` frame exists. `docs/adr/0008` records that gap and the exact
 *   wiring it needs; because the shell passes no warnings today, the banner below is hidden rather
 *   than filled with a guess. It renders prominently when it does appear, because a repository on a
 *   9P mount is a 10x-slower build and a Git lock hazard, not a cosmetic note.
 * * **`Unmanaged · Terminal <cwd>`.** `docs/specs/m5-panel-web.md` §Implementation Decisions §2 asks
 *   for the session's working directory in the unmanaged tag, and `AgentHeartbeatEvent` carries no
 *   `cwd` — the L1 bridge knows it but the protocol has no field for it. The tag therefore reads
 *   `Unmanaged · Terminal`, and the missing field is recorded in `docs/adr/0008` beside the frame
 *   gap so the two land together; inventing a path here would be worse than the shorter label.
 */
import { useState } from "react";
import type { ReactElement } from "react";

import type { AgentHeartbeatEvent } from "../api/client";
import type { PanelState } from "../api/sse_store";
import { selectAgentFleet, selectOpenCards } from "../api/sse_store";
import { formatHeartbeatAge } from "../lib/format";

/**
 * A local environment warning reported by the Work PC daemon.
 *
 * It is field-for-field `panel-worker::worktree_mgr::WslMountWarning`, deliberately: when the
 * `worker_warning` frame lands (`docs/adr/0008`) the wire payload becomes this interface with no
 * renaming, no dropped field and no second interpretation of what a warning is. Nothing produces one
 * today — the daemon logs the warning and the protocol has no `WorkerEvent` variant for it — which is
 * why the shell passes no `warnings` and the banner stays hidden rather than guessing.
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
  /** Clock for the heartbeat ages, injected so a test reads a fixed "now". */
  now?: () => number;
  /** Send feedback into a managed session. No Hub route exists yet (see the module docs). */
  onInjectFeedback?: (target: FleetSessionTarget, feedback: string) => void | Promise<void>;
  /** Abort a managed session. No Hub route exists yet (see the module docs). */
  onAbortSession?: (target: FleetSessionTarget) => void | Promise<void>;
  /** Environment warnings the daemon reported, e.g. a repository on a WSL `/mnt/<drive>` mount. */
  warnings?: readonly EnvWarning[];
}

/** The fleet monitor. */
export function FleetMonitor({
  state,
  now = () => Date.now(),
  onInjectFeedback,
  onAbortSession,
  warnings = [],
}: FleetMonitorProps): ReactElement {
  const fleet = selectAgentFleet(state);
  const managed = fleet.filter((session) => session.managed);
  const unmanaged = fleet.filter((session) => !session.managed);
  const bindings = sessionBindings(state);
  const actionable = onInjectFeedback !== undefined || onAbortSession !== undefined;

  return (
    <section className="fleet-monitor" aria-labelledby="fleet-title">
      <h2 id="fleet-title">Agent fleet</h2>

      <WslWarnings warnings={warnings} />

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
                  nowMs={now()}
                  {...(onInjectFeedback === undefined ? {} : { onInjectFeedback })}
                  {...(onAbortSession === undefined ? {} : { onAbortSession })}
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
                      Unmanaged · Terminal
                    </span>
                  </td>
                  <td>{session.state}</td>
                  <td>{session.active_tool ?? "—"}</td>
                  <td data-testid={`session-age-${session.session_id}`}>
                    {formatHeartbeatAge(session.reported_at_ms, now())}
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
          Feedback and abort need a Hub route the console does not have yet; the session controls
          stay disabled until one exists.
        </p>
      )}
    </section>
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
  const [composing, setComposing] = useState(false);
  const [feedback, setFeedback] = useState("");
  const [error, setError] = useState<string | null>(null);
  const target: FleetSessionTarget = { session_id: session.session_id, managed: true };

  async function send(): Promise<void> {
    if (onInjectFeedback === undefined) return;
    setError(null);
    try {
      await onInjectFeedback(target, feedback.trim());
      setFeedback("");
      setComposing(false);
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "The feedback did not reach the session.");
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
        <button
          type="button"
          disabled={onInjectFeedback === undefined}
          onClick={() => setComposing((open) => !open)}
        >
          Inject Feedback
        </button>
        <button
          type="button"
          disabled={onAbortSession === undefined}
          onClick={() => {
            void onAbortSession?.(target);
          }}
        >
          Abort Session
        </button>
        {composing && (
          <div className="feedback">
            <label htmlFor={`feedback-${session.session_id}`}>
              Feedback for {session.session_id}
            </label>
            <textarea
              id={`feedback-${session.session_id}`}
              value={feedback}
              onChange={(event) => setFeedback(event.target.value)}
            />
            <button
              type="button"
              disabled={onInjectFeedback === undefined || feedback.trim() === ""}
              onClick={() => void send()}
            >
              Send feedback
            </button>
          </div>
        )}
        {error !== null && <p role="alert">{error}</p>}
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
