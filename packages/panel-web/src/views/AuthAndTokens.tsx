/**
 * The Auth & Tokens console: administrator login, Worker `Node Token` issuance, and instant
 * revocation.
 *
 * `docs/specs/m5-panel-web.md` §Solution §5 and ticket M5-T1 spell the contract out:
 *
 * * **Login** posts to `POST /api/v1/auth/login`; a rejected password renders the Hub's own reason
 *   and leaves the shell signed out, while a `401` on any *other* route means the session expired
 *   and is handled by the shell (`api/client.ts` → `onUnauthorized`).
 * * **Issuance** shows the plaintext `Node Token` exactly once, inside a `role="status"` panel with
 *   a copy action, because the Hub stores only its SHA-256 and can never show it again. Dismissing
 *   the panel is irreversible by design — the token is not kept in component state afterwards.
 * * **The Worker list** is the Hub's answer, not a local guess: `last_seen_at_ms` renders as an age
 *   (`never connected` until the Worker calls in), and every mutation re-reads the list.
 * * **Revocation** is two-step. A single misclick must not cut a Worker off mid-ticket, so the row
 *   asks for confirmation first and only then sends `DELETE /api/v1/admin/worker-tokens/{id}`.
 *
 * No domain type is declared here: `WorkerTokenSummary`, `SessionResponse` and friends are the Hub
 * envelopes from `api/hub_rest.ts`, which are themselves built out of M1's generated types.
 */
import { useCallback, useEffect, useState } from "react";
import type { FormEvent, ReactElement } from "react";

import { ApiError, PanelClient } from "../api/client";
import type {
  IssueWorkerTokenResponse,
  SessionResponse,
  WorkerTokenSummary,
} from "../api/hub_rest";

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
}

/**
 * Render `last_seen_at_ms` as an age, or `never connected` for a Worker that has not called in yet.
 */
export function formatLastSeen(lastSeenAtMs: number | null, nowMs: number): string {
  if (lastSeenAtMs === null) return "never connected";
  const seconds = Math.floor(Math.max(0, nowMs - lastSeenAtMs) / 1_000);
  if (seconds < 5) return "last seen just now";
  if (seconds < 60) return `last seen ${seconds} s ago`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `last seen ${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `last seen ${hours} h ago`;
  return `last seen ${Math.floor(hours / 24)} d ago`;
}

/** The Auth & Tokens view. */
export function AuthAndTokens({
  client,
  session,
  onSessionChange,
  now = () => Date.now(),
  clipboard,
}: AuthAndTokensProps): ReactElement {
  if (session === null) {
    return <LoginPanel client={client} onSessionChange={onSessionChange} />;
  }
  return (
    <TokenConsole
      client={client}
      session={session}
      now={now}
      {...(clipboard === undefined ? {} : { clipboard })}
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
      const session = await client.login(username, password);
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

/** The signed-in Worker Node Token console. */
function TokenConsole({
  client,
  session,
  now,
  clipboard,
}: {
  client: PanelClient;
  session: SessionResponse;
  now: () => number;
  clipboard?: ClipboardWriter;
}): ReactElement {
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

  async function issue(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    setIssuing(true);
    setIssueError(null);
    try {
      const token = await client.issueWorkerToken(name.trim());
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

  return (
    <section className="tokens" aria-labelledby="tokens-title">
      <header>
        <h1 id="tokens-title">Worker node tokens</h1>
        <p className="session">
          Signed in as <strong>{session.username}</strong>
        </p>
      </header>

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
              <td>{formatLastSeen(worker.last_seen_at_ms, now())}</td>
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
    </section>
  );
}

/** The sentence a Commander should read: the Hub's own message when the Hub answered. */
function messageOf(failure: unknown): string {
  if (failure instanceof ApiError) return failure.message;
  if (failure instanceof Error) return failure.message;
  return "The Hub could not be reached.";
}
