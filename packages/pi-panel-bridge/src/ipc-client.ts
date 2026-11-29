import { request } from "node:http";

// The single HTTP edge to `panel-worker`'s `local_ipc` server.
//
// Every L1 tool talks to the Worker the same way: `POST $PANEL_IPC_URL<endpoint>` with the
// `X-Panel-Ipc-Token` header (`crates/panel-worker/src/local_ipc.rs`), a
// `{"type": "<kind>", "data": {…}}` body, and one of four answers:
//
// * `200` — a `LocalIpcResponse` envelope; the submission or ask was accepted.
// * `422` — `{"type": "violations", "data": {"violations": [ViolationEntry…]}}`; the agent must fix
//   the named fields and call the tool again in the *same* turn (`GLOSSARY.md` §5 `InTurnValidation`).
// * other `4xx`/`5xx` — `{status, code, message}`; a transport-level failure such as `401`
//   (stale `~/.panel/ipc.token`) or `503` (the Worker's outbound queue is unavailable).
// * nothing — the daemon is not listening.
//
// Classifying those four cases once, here, is what keeps each tool's error text honest instead of
// hoping a generic exception reads well to the model.

/** One field-level violation, exactly as `panel-protocol`'s `ViolationEntry` serializes. */
export interface ViolationEntry {
  readonly source: "schema" | "dag" | "report" | "sanitizer" | (string & {});
  readonly field_path: string;
  readonly code: string;
  readonly message: string;
  readonly remediation_hint: string;
}

/** What one IPC call produced. */
export type IpcOutcome =
  | { readonly kind: "accepted"; readonly body: unknown }
  | {
      readonly kind: "violations";
      readonly sessionId: string | undefined;
      readonly violations: readonly ViolationEntry[];
    }
  | { readonly kind: "rejected"; readonly status: number; readonly message: string }
  | { readonly kind: "transport_error"; readonly message: string };

/** Where the Worker listens, and the token it demands. */
export interface PanelIpcClientOptions {
  readonly baseUrl: string;
  readonly token: string;
  readonly timeoutMs?: number;
}

/** How long a synchronous in-turn call waits before it gives up on the Worker. */
export const DEFAULT_IPC_TIMEOUT_MS = 30_000;

/** How long `POST /ipc/v1/human/ask` may block: it waits for the Commander (`local_ipc` waits 600s). */
export const HUMAN_ASK_TIMEOUT_MS = 660_000;

/** What every L1 tool needs from the Worker: one classified POST. */
export interface IpcTransport {
  post(
    endpoint: string,
    kind: string,
    data: unknown,
    options?: { readonly timeoutMs?: number },
  ): Promise<IpcOutcome>;
}

/** A loopback IPC client. One instance per session is enough; it holds no connection pool. */
export class PanelIpcClient implements IpcTransport {
  private readonly baseUrl: string;
  private readonly token: string;
  private readonly timeoutMs: number;

  constructor(options: PanelIpcClientOptions) {
    this.baseUrl = options.baseUrl.replace(/\/+$/, "");
    this.token = options.token;
    this.timeoutMs = options.timeoutMs ?? DEFAULT_IPC_TIMEOUT_MS;
  }

  /** Posts one `LocalIpcRequest` envelope and classifies the answer. */
  async post(
    endpoint: string,
    kind: string,
    data: unknown,
    options: { readonly timeoutMs?: number } = {},
  ): Promise<IpcOutcome> {
    const url = `${this.baseUrl}${endpoint}`;
    const payload = JSON.stringify({ type: kind, data });
    let status: number;
    let raw: string;
    try {
      const answer = await requestJson(url, payload, this.token, options.timeoutMs ?? this.timeoutMs);
      status = answer.status;
      raw = answer.body;
    } catch (error) {
      return { kind: "transport_error", message: describeTransportError(url, error) };
    }

    const parsed = parseJson(raw);
    if (status === 200) {
      return { kind: "accepted", body: parsed };
    }
    if (status === 422) {
      const envelope = asRecord(asRecord(parsed)?.["data"]);
      const violations = Array.isArray(envelope?.["violations"])
        ? (envelope["violations"] as unknown[]).filter(isViolationEntry)
        : [];
      const sessionId = envelope?.["session_id"];
      return {
        kind: "violations",
        sessionId: typeof sessionId === "string" ? sessionId : undefined,
        violations,
      };
    }
    return { kind: "rejected", status, message: rejectionMessage(status, parsed, raw) };
  }
}

/** The message a non-422 rejection carries, falling back to the raw body then to the status. */
function rejectionMessage(status: number, parsed: unknown, raw: string): string {
  const record = asRecord(parsed);
  const message = record?.["message"];
  if (typeof message === "string" && message.trim().length > 0) {
    return `HTTP ${status}: ${message}`;
  }
  const trimmed = raw.trim();
  return trimmed.length > 0 ? `HTTP ${status}: ${trimmed}` : `HTTP ${status}`;
}

function describeTransportError(url: string, error: unknown): string {
  const detail = error instanceof Error ? error.message : String(error);
  return `the panel-worker IPC server at ${url} did not answer: ${detail}`;
}

function isViolationEntry(value: unknown): value is ViolationEntry {
  const record = asRecord(value);
  return (
    record !== undefined &&
    typeof record["field_path"] === "string" &&
    typeof record["message"] === "string" &&
    typeof record["remediation_hint"] === "string"
  );
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : undefined;
}

function parseJson(raw: string): unknown {
  if (raw.length === 0) {
    return undefined;
  }
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return raw;
  }
}

/** One POST with a hard deadline, resolving with the status and the raw body. */
async function requestJson(
  url: string,
  payload: string,
  token: string,
  timeoutMs: number,
): Promise<{ status: number; body: string }> {
  return await new Promise((resolve, reject) => {
    const outgoing = request(
      url,
      {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "content-length": Buffer.byteLength(payload),
          "X-Panel-Ipc-Token": token,
        },
        timeout: timeoutMs,
      },
      (incoming) => {
        const chunks: Buffer[] = [];
        incoming.on("data", (chunk: Buffer) => chunks.push(chunk));
        incoming.on("end", () =>
          resolve({ status: incoming.statusCode ?? 0, body: Buffer.concat(chunks).toString("utf8") }),
        );
        incoming.on("error", reject);
      },
    );
    outgoing.on("timeout", () => {
      outgoing.destroy(new Error(`the request exceeded ${timeoutMs}ms`));
    });
    outgoing.on("error", reject);
    outgoing.end(payload);
  });
}

/**
 * The transport a session gets when `PANEL_IPC_URL`/`PANEL_IPC_TOKEN` are not set.
 *
 * It exists so a misconfigured session still reaches every tool's ordinary error path instead of
 * crashing the extension at load time: the model reads "the Worker endpoint is not configured" and
 * stops, which is the honest outcome, and no tool silently reports success it never verified.
 */
export function missingIpcTransport(reason: string): IpcTransport {
  return {
    post: async () => ({ kind: "transport_error", message: reason }),
  };
}
