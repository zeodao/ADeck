/**
 * The CSRF-aware REST client for `panel-hub`'s Web-session island.
 *
 * Every read the console makes goes through [`PanelClient.request`], which is the one place that
 * applies the two invariants `docs/specs/m5-panel-web.md` §"Implementation Decisions §1" names:
 *
 * * `credentials: "same-origin"` — the session cookie travels with the request, because the Hub
 *   authenticates the console by cookie, not by a bearer token it would have to store somewhere
 *   script-readable.
 * * `X-CSRF-Token` on `POST` / `PUT` / `DELETE` only — the Hub's `require_web_session` rejects a
 *   mutation without it (`403 csrf_rejected`), and sending it on a `GET` would leak the token into
 *   caches and logs for no benefit.
 *
 * A `401` means the session is gone (expired, or logged out in another tab). [`PanelClient`] reports
 * that once through `onUnauthorized` so the shell can drop to the login screen, and still rejects
 * with an [`ApiError`] so a caller that wants to render the failure can. Login itself is the
 * exception: its `401` is `invalid_credentials`, a form error, not an expiry.
 *
 * Domain types are imported straight from M1's generated declarations — this module adds HTTP
 * transport, never a second copy of the protocol.
 *
 * @see docs/specs/m5-panel-web.md §"Implementation Decisions §1: CSRF & Credentials"
 * @see crates/panel-hub/src/lib.rs (the route table)
 */
import type { OpenQuestion, QuestionAnswer } from "../../../../schemas/typescript/panel-protocol";
import type {
  AttentionInboxResponse,
  BatchResolveReply,
  BatchResolveRequest,
  BriefDetailResponse,
  BriefSummary,
  CreateBriefReply,
  CreateBriefRequest,
  CreateProjectRequest,
  IssueWorkerTokenResponse,
  LoginResponse,
  ProjectDetailResponse,
  ProjectResponse,
  ResolveCardRequest,
  ResolveReply,
  RevokedWorkerToken,
  SessionResponse,
  WorkerTokenList,
} from "./hub_rest";

/** The header the Hub compares against the session's CSRF token on every mutation. */
export const CSRF_HEADER = "X-CSRF-Token";

/** The Hub's live update stream (`GET /api/v1/events/stream`). */
export const EVENT_STREAM_PATH = "/api/v1/events/stream";

/** The Hub's login route; its `401` is a credential error rather than an expired session. */
export const LOGIN_PATH = "/api/v1/auth/login";

/** HTTP methods the console issues. */
export type HttpMethod = "GET" | "POST" | "PUT" | "DELETE";

/** The `fetch` shape the client needs, so a test can hand it a scripted transport. */
export type FetchLike = (input: string, init?: RequestInit) => Promise<Response>;

/** One Hub failure: the HTTP status plus the Hub's stable machine-readable `error` code. */
export class ApiError extends Error {
  /** HTTP status code. */
  readonly status: number;
  /** The Hub's stable `error` code, e.g. `unauthenticated`, `csrf_rejected`. */
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
  }

  /** Whether this failure means the Web session is gone. */
  get isUnauthenticated(): boolean {
    return this.status === 401;
  }
}

/** What the client needs to talk to a Hub. */
export interface PanelClientOptions {
  /** Origin prefix, e.g. `https://panel.example`; same-origin (empty) by default. */
  baseUrl?: string;
  /** Transport override; `globalThis.fetch` by default. */
  fetch?: FetchLike;
  /**
   * Called once per `401` that means the session expired, so the shell can show the login screen.
   * Login's own `401` never reaches it.
   */
  onUnauthorized?: (error: ApiError) => void;
}

/** What one request may carry. */
interface RequestOptions {
  body?: unknown;
  /** Set `false` for the mutation-free handshake routes (login) that cannot carry a token yet. */
  csrf?: boolean;
  signal?: AbortSignal;
}

/**
 * Map the Commander's selections to the wire payload the resolve route takes.
 *
 * `ComparisonReport.open_questions` is authored upstream (`QuestionAnswer` in the protocol), while
 * the Spec Studio holds the Commander's choices in a `question_id → answer` map; this is the one
 * conversion between the two, so a decision cannot send an answer for a question it never showed.
 */
export function buildQuestionAnswers(
  questions: readonly OpenQuestion[],
  selected: Readonly<Record<string, string>>,
): QuestionAnswer[] {
  const answers: QuestionAnswer[] = [];
  for (const question of questions) {
    const answer = selected[question.question_id];
    if (answer === undefined) continue;
    answers.push({ question_id: question.question_id, answer });
  }
  return answers;
}

/** The console's typed view of the Hub's Web-session island. */
export class PanelClient {
  private readonly baseUrl: string;
  private readonly transport: FetchLike;
  private token: string | null = null;
  private unauthorized: ((error: ApiError) => void) | undefined;

  constructor(options: PanelClientOptions = {}) {
    this.baseUrl = options.baseUrl ?? "";
    this.transport = options.fetch ?? ((input, init) => globalThis.fetch(input, init));
    this.unauthorized = options.onUnauthorized;
  }

  /** The CSRF token this client will echo, or `null` before login / after logout. */
  get csrfToken(): string | null {
    return this.token;
  }

  /** Replace the handler that runs when a session expires. */
  set onUnauthorized(handler: ((error: ApiError) => void) | undefined) {
    this.unauthorized = handler;
  }

  /** Adopt a CSRF token recovered outside `login` (a reload's `GET /api/v1/auth/session`). */
  setCsrfToken(token: string | null): void {
    this.token = token;
  }

  /** The absolute URL of the Hub's SSE stream. */
  eventStreamUrl(): string {
    return `${this.baseUrl}${EVENT_STREAM_PATH}`;
  }

  /** One request, with credentials and (for mutations) the CSRF token attached. */
  async request<T>(method: HttpMethod, path: string, options: RequestOptions = {}): Promise<T> {
    const headers: Record<string, string> = { accept: "application/json" };
    if (options.body !== undefined) headers["content-type"] = "application/json";
    if (method !== "GET" && options.csrf !== false && this.token !== null) {
      headers[CSRF_HEADER] = this.token;
    }

    const init: RequestInit = { method, headers, credentials: "same-origin" };
    if (options.body !== undefined) init.body = JSON.stringify(options.body);
    if (options.signal !== undefined) init.signal = options.signal;

    const response = await this.transport(`${this.baseUrl}${path}`, init);
    if (!response.ok) throw await this.failure(path, response);

    if (response.status === 204) return undefined as T;
    return (await response.json()) as T;
  }

  // -------------------------------------------------------------------------
  // Session
  // -------------------------------------------------------------------------

  /** `POST /api/v1/auth/login`: exchange credentials for a session cookie plus CSRF token. */
  async login(username: string, password: string): Promise<LoginResponse> {
    const session = await this.request<LoginResponse>("POST", LOGIN_PATH, {
      body: { username, password },
      csrf: false,
    });
    this.token = session.csrf_token;
    return session;
  }

  /** `GET /api/v1/auth/session`: re-bootstrap the CSRF token after a page reload. */
  async currentSession(): Promise<SessionResponse> {
    const session = await this.request<SessionResponse>("GET", "/api/v1/auth/session");
    this.token = session.csrf_token;
    return session;
  }

  /** `POST /api/v1/auth/logout`: delete the Hub-side session and forget the CSRF token. */
  async logout(): Promise<void> {
    await this.request<void>("POST", "/api/v1/auth/logout");
    this.token = null;
  }

  // -------------------------------------------------------------------------
  // Worker Node Tokens (`views/AuthAndTokens.tsx`)
  // -------------------------------------------------------------------------

  /** `GET /api/v1/admin/worker-tokens`: every Worker with its liveness. */
  workerTokens(): Promise<WorkerTokenList> {
    return this.request<WorkerTokenList>("GET", "/api/v1/admin/worker-tokens");
  }

  /** `POST /api/v1/admin/worker-tokens`: mint a Node Token; the plaintext comes back once. */
  issueWorkerToken(name: string): Promise<IssueWorkerTokenResponse> {
    return this.request<IssueWorkerTokenResponse>("POST", "/api/v1/admin/worker-tokens", {
      body: { name },
    });
  }

  /** `DELETE /api/v1/admin/worker-tokens/{worker_id}`: revoke immediately. */
  revokeWorkerToken(workerId: string): Promise<RevokedWorkerToken> {
    return this.request<RevokedWorkerToken>(
      "DELETE",
      `/api/v1/admin/worker-tokens/${encodeURIComponent(workerId)}`,
    );
  }

  // -------------------------------------------------------------------------
  // Projects, briefs and the ticket DAG
  // -------------------------------------------------------------------------

  /** `GET /api/v1/projects`. */
  projects(): Promise<ProjectResponse[]> {
    return this.request<ProjectResponse[]>("GET", "/api/v1/projects");
  }

  /** `GET /api/v1/projects/{project_id}`: one project plus its briefs. */
  project(projectId: string): Promise<ProjectDetailResponse> {
    return this.request<ProjectDetailResponse>(
      "GET",
      `/api/v1/projects/${encodeURIComponent(projectId)}`,
    );
  }

  /** `POST /api/v1/projects`: bind a repository to a Worker. */
  createProject(body: CreateProjectRequest): Promise<ProjectResponse> {
    return this.request<ProjectResponse>("POST", "/api/v1/projects", { body });
  }

  /** `GET /api/v1/projects/{project_id}/briefs`. */
  briefs(projectId: string): Promise<BriefSummary[]> {
    return this.request<BriefSummary[]>(
      "GET",
      `/api/v1/projects/${encodeURIComponent(projectId)}/briefs`,
    );
  }

  /** `POST /api/v1/projects/{project_id}/briefs`: freeze Stage 1 and open Stage 2. */
  createBrief(projectId: string, body: CreateBriefRequest): Promise<CreateBriefReply> {
    return this.request<CreateBriefReply>(
      "POST",
      `/api/v1/projects/${encodeURIComponent(projectId)}/briefs`,
      { body },
    );
  }

  /** `GET /api/v1/briefs/{brief_id}`: the round, the DAG and the open decisions. */
  brief(briefId: string): Promise<BriefDetailResponse> {
    return this.request<BriefDetailResponse>(
      "GET",
      `/api/v1/briefs/${encodeURIComponent(briefId)}`,
    );
  }

  // -------------------------------------------------------------------------
  // Attention Inbox
  // -------------------------------------------------------------------------

  /** `GET /api/v1/attention-inbox`: open cards ranked by ROI. */
  inbox(): Promise<AttentionInboxResponse> {
    return this.request<AttentionInboxResponse>("GET", "/api/v1/attention-inbox");
  }

  /** `POST /api/v1/attention-inbox/{card_id}/resolve`: one Commander decision. */
  resolveCard(cardId: string, body: ResolveCardRequest): Promise<ResolveReply> {
    return this.request<ResolveReply>(
      "POST",
      `/api/v1/attention-inbox/${encodeURIComponent(cardId)}/resolve`,
      { body },
    );
  }

  /** `POST /api/v1/attention-inbox/batch-resolve`: one Quick Batch decision. */
  resolveBatch(body: BatchResolveRequest): Promise<BatchResolveReply> {
    return this.request<BatchResolveReply>("POST", "/api/v1/attention-inbox/batch-resolve", {
      body,
    });
  }

  private async failure(path: string, response: Response): Promise<ApiError> {
    const body = await readJson(response);
    const code = isRecord(body) && typeof body["error"] === "string" ? body["error"] : `http_${response.status}`;
    const message =
      isRecord(body) && typeof body["message"] === "string"
        ? body["message"]
        : response.statusText || `HTTP ${response.status}`;
    const error = new ApiError(response.status, code, message);
    // Login's `401` is `invalid_credentials`, a form error: the console is already on the login
    // screen and must not be told its session expired.
    if (error.isUnauthenticated && path !== LOGIN_PATH) this.unauthorized?.(error);
    return error;
  }
}

/** Read a response body as JSON; a non-JSON error body is not itself an error. */
async function readJson(response: Response): Promise<unknown> {
  try {
    return (await response.json()) as unknown;
  } catch {
    return undefined;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}
