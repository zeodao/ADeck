/**
 * Playwright network + SSE mock harness for `panel-web`.
 *
 * All REST routes under `/api/v1/*` are intercepted with Playwright's `page.route`, preserving real
 * browser `fetch`, JSON encoding, HTTP error handling, and `X-CSRF-Token` headers. The SSE stream
 * (`/api/v1/events/stream`) is backed by an injected `EventSource` shim so tests can deterministically
 * push Hub frames or simulate stream drops without flaky long-lived HTTP responses.
 */
import type { Page, Route } from "@playwright/test";

import type {
  AcceptanceBundle,
  AttentionCard,
  ImplementFlowLedgerSnapshot,
  RequirementBrief,
} from "../../src/api/client";
import type {
  AgentSessionResponse,
  BriefSummary,
  CreateBriefRequest,
  CreateProjectRequest,
  IssueWorkerTokenRequest,
  LoginRequest,
  ProjectResponse,
  QuickBatch,
  ResolveCardRequest,
  RoundResponse,
  SessionResponse,
  TicketResponse,
  UpdateProjectRequest,
  WorkerTokenSummary,
} from "../../src/api/hub_rest";

export interface RecordedRequest {
  method: string;
  path: string;
  csrfHeader: string | undefined;
  body: unknown;
}

export interface MockHubOptions {
  /** Signed-in session on initial load; `null` starts on the login screen. */
  session?: SessionResponse | null;
  /** Credentials accepted by `POST /api/v1/auth/login`. */
  credentials?: { username: string; password: string };
  /** CSRF token returned on login / session bootstrap. */
  csrfToken?: string;
  /** When set, `GET /api/v1/auth/session` fails with this error (e.g., 503 outage). */
  bootstrapError?: { status: number; code: string; message: string } | null;
  workers?: WorkerTokenSummary[];
  projects?: ProjectResponse[];
  briefs?: BriefSummary[];
  rounds?: Record<string, RoundResponse | null>;
  tickets?: Record<string, TicketResponse[]>;
  cards?: AttentionCard[];
  batches?: QuickBatch[];
  acceptanceBundles?: Record<string, AcceptanceBundle | null>;
  ledgers?: Record<string, ImplementFlowLedgerSnapshot | null>;
  sessions?: AgentSessionResponse[];
}

const DEFAULT_CSRF = "csrf-playwright-token";

interface MockSseWindow {
  __mockSse?: {
    emit(eventName: string, rawData: string): void;
    drop(): void;
    connectionCount(): number;
  };
}

export class MockHub {
  readonly page: Page;
  session: SessionResponse | null;
  credentials: { username: string; password: string };
  csrfToken: string;
  bootstrapError: { status: number; code: string; message: string } | null;
  workers: WorkerTokenSummary[];
  projects: ProjectResponse[];
  briefs: BriefSummary[];
  rounds: Record<string, RoundResponse | null>;
  tickets: Record<string, TicketResponse[]>;
  cards: AttentionCard[];
  batches: QuickBatch[];
  acceptanceBundles: Record<string, AcceptanceBundle | null>;
  ledgers: Record<string, ImplementFlowLedgerSnapshot | null>;
  sessions: AgentSessionResponse[];
  readonly requests: RecordedRequest[] = [];
  private nextWorkerSeq = 100;
  private nextProjectSeq = 100;
  private nextCmdSeq = 1;

  private constructor(page: Page, options: MockHubOptions) {
    this.page = page;
    this.csrfToken = options.csrfToken ?? DEFAULT_CSRF;
    this.credentials = options.credentials ?? { username: "commander", password: "secret-password" };
    this.session =
      options.session === undefined
        ? {
            user_id: "user-1",
            username: this.credentials.username,
            csrf_token: this.csrfToken,
            expires_at_ms: Date.now() + 3_600_000,
          }
        : options.session;
    this.bootstrapError = options.bootstrapError ?? null;
    this.workers = [...(options.workers ?? [])];
    this.projects = [...(options.projects ?? [])];
    this.briefs = [...(options.briefs ?? [])];
    this.rounds = { ...(options.rounds ?? {}) };
    this.tickets = { ...(options.tickets ?? {}) };
    this.cards = [...(options.cards ?? [])];
    this.batches = [...(options.batches ?? [])];
    this.acceptanceBundles = { ...(options.acceptanceBundles ?? {}) };
    this.ledgers = { ...(options.ledgers ?? {}) };
    this.sessions = [...(options.sessions ?? [])];
  }

  /** Install the SSE shim and `/api/v1/**` route interceptor on `page`. */
  static async install(page: Page, options: MockHubOptions = {}): Promise<MockHub> {
    const hub = new MockHub(page, options);

    await page.addInitScript(() => {
      type Listener = (event: { data: string }) => void;

      class FakeEventSource {
        readonly url: string;
        readyState = 1;
        onerror: ((event?: unknown) => void) | null = null;
        onopen: ((event?: unknown) => void) | null = null;
        private readonly listeners = new Map<string, Set<Listener>>();

        constructor(url: string) {
          this.url = url;
          sources.add(this);
          openedCount += 1;
          queueMicrotask(() => {
            if (this.readyState === 1) this.onopen?.({});
          });
        }

        addEventListener(name: string, listener: Listener): void {
          let set = this.listeners.get(name);
          if (set === undefined) {
            set = new Set();
            this.listeners.set(name, set);
          }
          set.add(listener);
        }

        removeEventListener(name: string, listener: Listener): void {
          this.listeners.get(name)?.delete(listener);
        }

        close(): void {
          this.readyState = 2;
          sources.delete(this);
        }

        dispatchFrame(name: string, rawData: string): void {
          if (this.readyState !== 1) return;
          for (const listener of this.listeners.get(name) ?? []) {
            listener({ data: rawData });
          }
        }

        triggerError(): void {
          if (this.readyState !== 1) return;
          this.onerror?.(new Event("error"));
        }
      }

      const sources = new Set<FakeEventSource>();
      let openedCount = 0;

      (window as unknown as { EventSource: typeof FakeEventSource }).EventSource = FakeEventSource;
      (window as unknown as MockSseWindow).__mockSse = {
        emit(eventName: string, rawData: string) {
          for (const source of [...sources]) {
            source.dispatchFrame(eventName, rawData);
          }
        },
        drop() {
          for (const source of [...sources]) {
            source.triggerError();
          }
        },
        connectionCount() {
          return openedCount;
        },
      };
    });

    await page.route("**/api/v1/**", (route) => hub.handleRoute(route));
    return hub;
  }

  /** Push one Hub SSE frame (`{ type, data }`) to the browser's active EventSource. */
  async emit(type: string, data: unknown): Promise<void> {
    const raw = JSON.stringify({ type, data });
    await this.page.evaluate(
      ({ eventName, payload }) => {
        (window as unknown as MockSseWindow).__mockSse?.emit(eventName, payload);
      },
      { eventName: type, payload: raw },
    );
  }

  /** Simulate a dropped SSE socket so `SseStore` enters `reconnecting` and re-fetches. */
  async dropStream(): Promise<void> {
    await this.page.evaluate(() => {
      (window as unknown as MockSseWindow).__mockSse?.drop();
    });
  }

  /** Return all recorded requests matching `method` and optional path prefix. */
  recorded(method: string, pathPrefix?: string): RecordedRequest[] {
    return this.requests.filter(
      (req) => req.method === method && (pathPrefix === undefined || req.path.startsWith(pathPrefix)),
    );
  }

  private async handleRoute(route: Route): Promise<void> {
    const request = route.request();
    const method = request.method();
    const url = new URL(request.url());
    const path = url.pathname;
    const headers = request.headers();
    const csrfHeader = headers["x-csrf-token"];

    let body: unknown = undefined;
    const rawBody = request.postData();
    if (rawBody !== null && rawBody !== "") {
      try {
        body = JSON.parse(rawBody) as unknown;
      } catch {
        body = rawBody;
      }
    }

    this.requests.push({ method, path, csrfHeader, body });

    // --- Auth routes ---
    if (method === "GET" && path === "/api/v1/auth/session") {
      if (this.bootstrapError !== null) {
        return json(route, this.bootstrapError.status, {
          error: this.bootstrapError.code,
          message: this.bootstrapError.message,
        });
      }
      if (this.session === null) {
        return json(route, 401, { error: "unauthenticated", message: "Not signed in" });
      }
      return json(route, 200, this.session);
    }

    if (method === "POST" && path === "/api/v1/auth/login") {
      const creds = body as LoginRequest;
      if (
        creds?.username === this.credentials.username &&
        creds?.password === this.credentials.password
      ) {
        this.session = {
          user_id: "user-1",
          username: creds.username,
          csrf_token: this.csrfToken,
          expires_at_ms: Date.now() + 3_600_000,
        };
        return json(route, 200, this.session);
      }
      return json(route, 401, {
        error: "invalid_credentials",
        message: "Invalid username or password",
      });
    }

    if (method === "POST" && path === "/api/v1/auth/logout") {
      if (!this.checkAuth(route, method, csrfHeader)) return;
      this.session = null;
      return route.fulfill({ status: 204 });
    }

    // All remaining routes require an active session (and CSRF on mutations).
    if (!this.checkAuth(route, method, csrfHeader)) return;

    // --- Worker tokens ---
    if (method === "GET" && path === "/api/v1/admin/worker-tokens") {
      return json(route, 200, { workers: this.workers });
    }

    if (method === "POST" && path === "/api/v1/admin/worker-tokens") {
      const req = body as IssueWorkerTokenRequest;
      const trimmed = req.name.trim();
      if (this.workers.some((w) => w.name === trimmed && w.status === "active")) {
        return json(route, 409, {
          error: "worker_name_taken",
          message: `Worker name "${trimmed}" is already active`,
        });
      }
      this.nextWorkerSeq += 1;
      const workerId = `worker-${this.nextWorkerSeq}`;
      const nodeToken = `pnt_live_secret_${this.nextWorkerSeq}`;
      const issuedAt = Date.now();
      const summary: WorkerTokenSummary = {
        worker_id: workerId,
        name: trimmed,
        status: "active",
        last_seen_at_ms: null,
        last_ack_seq_id: 0,
        revoked_at_ms: null,
      };
      this.workers = [...this.workers, summary];
      return json(route, 201, {
        worker_id: workerId,
        name: trimmed,
        node_token: nodeToken,
        issued_at_ms: issuedAt,
      });
    }

    const revokeMatch = /^\/api\/v1\/admin\/worker-tokens\/([^/]+)$/.exec(path);
    if (method === "DELETE" && revokeMatch !== null) {
      const workerId = decodeURIComponent(revokeMatch[1] ?? "");
      const existing = this.workers.find((w) => w.worker_id === workerId);
      if (existing === undefined) {
        return json(route, 404, { error: "not_found", message: `Unknown worker ${workerId}` });
      }
      const revokedAt = Date.now();
      this.workers = this.workers.map((w) =>
        w.worker_id === workerId ? { ...w, status: "revoked", revoked_at_ms: revokedAt } : w,
      );
      return json(route, 200, {
        worker_id: workerId,
        status: "revoked",
        revoked_at_ms: revokedAt,
      });
    }

    // --- Attention Inbox ---
    if (method === "GET" && path === "/api/v1/attention-inbox") {
      const openCards = this.cards.filter((c) => c.status === "open");
      return json(route, 200, { cards: openCards, batches: this.batches });
    }

    if (method === "POST" && path === "/api/v1/attention-inbox/batch-resolve") {
      const req = body as {
        batch_group_id: string;
        chosen_option_id: string;
        exclude_card_ids?: string[];
      };
      const batch = this.batches.find((b) => b.batch_group_id === req.batch_group_id);
      if (batch === undefined) {
        return json(route, 404, { error: "batch_not_found", message: "Batch not found" });
      }
      const excluded = new Set(req.exclude_card_ids ?? []);
      const resolvedIds = batch.card_ids.filter((id) => !excluded.has(id));
      this.cards = this.cards.filter((c) => !resolvedIds.includes(c.card_id));
      this.batches = this.batches
        .map((b) =>
          b.batch_group_id === req.batch_group_id
            ? { ...b, card_ids: b.card_ids.filter((id) => excluded.has(id)) }
            : b,
        )
        .filter((b) => b.card_ids.length > 0);
      return json(route, 200, {
        batch_group_id: req.batch_group_id,
        resolved_card_ids: resolvedIds,
      });
    }

    const resolveCardMatch = /^\/api\/v1\/attention-inbox\/([^/]+)\/resolve$/.exec(path);
    if (method === "POST" && resolveCardMatch !== null) {
      const cardId = decodeURIComponent(resolveCardMatch[1] ?? "");
      const req = body as ResolveCardRequest;
      const card = this.cards.find((c) => c.card_id === cardId);
      if (card === undefined) {
        return json(route, 404, { error: "card_not_found", message: `Card ${cardId} not found` });
      }
      this.cards = this.cards.filter((c) => c.card_id !== cardId);
      const dispatched =
        req.ticket_dag != null ? req.ticket_dag.tickets.map((t) => t.ticket_id) : [];
      return json(route, 200, {
        card_id: cardId,
        resolution: {
          chosen_option_id: req.chosen_option_id,
          decided_at_ms: Date.now(),
        },
        dispatched_ticket_ids: dispatched,
      });
    }

    // --- Projects & Briefs ---
    if (method === "GET" && path === "/api/v1/projects") {
      return json(route, 200, this.projects);
    }

    if (method === "POST" && path === "/api/v1/projects") {
      const req = body as CreateProjectRequest;
      this.nextProjectSeq += 1;
      const created: ProjectResponse = {
        project_id: `proj-${this.nextProjectSeq}`,
        name: req.name.trim(),
        worker_id: req.worker_id ?? null,
        current_stage: "discuss",
        baseline_commit_sha: null,
        baseline_facts: null,
      };
      this.projects = [...this.projects, created];
      return json(route, 201, created);
    }

    const projectDetailMatch = /^\/api\/v1\/projects\/([^/]+)$/.exec(path);
    if (method === "GET" && projectDetailMatch !== null) {
      const projectId = decodeURIComponent(projectDetailMatch[1] ?? "");
      const project = this.projects.find((p) => p.project_id === projectId);
      if (project === undefined) {
        return json(route, 404, { error: "project_not_found", message: "Project not found" });
      }
      const briefs = this.briefs.filter((b) => b.project_id === projectId);
      return json(route, 200, { project, briefs });
    }

    if (method === "PATCH" && projectDetailMatch !== null) {
      const projectId = decodeURIComponent(projectDetailMatch[1] ?? "");
      const req = body as UpdateProjectRequest;
      const existing = this.projects.find((p) => p.project_id === projectId);
      if (existing === undefined) {
        return json(route, 404, { error: "project_not_found", message: "Project not found" });
      }
      const updated: ProjectResponse = { ...existing, worker_id: req.worker_id };
      this.projects = this.projects.map((p) => (p.project_id === projectId ? updated : p));
      return json(route, 200, updated);
    }

    const createBriefMatch = /^\/api\/v1\/projects\/([^/]+)\/briefs$/.exec(path);
    if (method === "POST" && createBriefMatch !== null) {
      const projectId = decodeURIComponent(createBriefMatch[1] ?? "");
      const req = body as CreateBriefRequest;
      const brief: RequirementBrief = req.brief;
      const summary: BriefSummary = {
        brief_id: brief.brief_id,
        project_id: projectId,
        requirement: brief,
        fast_track: brief.fast_track,
        stage2_substate: "worker_exploring",
        active_round: 1,
        stage: "specify",
      };
      this.briefs = [...this.briefs, summary];
      return json(route, 201, { brief: summary });
    }

    // --- Fleet Monitor sessions ---
    if (method === "GET" && path === "/api/v1/sessions") {
      const workerFilter = url.searchParams.get("worker_id");
      const sessions =
        workerFilter === null
          ? this.sessions
          : this.sessions.filter((s) => s.worker_id === workerFilter);
      return json(route, 200, { sessions });
    }

    const sessionFeedbackMatch = /^\/api\/v1\/sessions\/([^/]+)\/feedback$/.exec(path);
    if (method === "POST" && sessionFeedbackMatch !== null) {
      const sessionId = decodeURIComponent(sessionFeedbackMatch[1] ?? "");
      const existing = this.sessions.find((s) => s.session_id === sessionId);
      if (existing !== undefined && !existing.managed) {
        return json(route, 409, {
          error: "unmanaged_session",
          message: "Cannot inject feedback into an unmanaged session",
        });
      }
      const cmdId = `cmd-${this.nextCmdSeq++}`;
      return json(route, 200, {
        session_id: sessionId,
        worker_id: existing?.worker_id ?? "worker-1",
        cmd_id: cmdId,
      });
    }

    const sessionAbortMatch = /^\/api\/v1\/sessions\/([^/]+)\/abort$/.exec(path);
    if (method === "POST" && sessionAbortMatch !== null) {
      const sessionId = decodeURIComponent(sessionAbortMatch[1] ?? "");
      const existing = this.sessions.find((s) => s.session_id === sessionId);
      if (existing !== undefined && !existing.managed) {
        return json(route, 409, {
          error: "unmanaged_session",
          message: "Cannot abort an unmanaged session",
        });
      }
      const cmdId = `cmd-${this.nextCmdSeq++}`;
      return json(route, 200, {
        session_id: sessionId,
        worker_id: existing?.worker_id ?? "worker-1",
        cmd_id: cmdId,
      });
    }

    const bundleMatch = /^\/api\/v1\/briefs\/([^/]+)\/acceptance-bundle$/.exec(path);
    if (method === "GET" && bundleMatch !== null) {
      const briefId = decodeURIComponent(bundleMatch[1] ?? "");
      return json(route, 200, {
        brief_id: briefId,
        bundle: this.acceptanceBundles[briefId] ?? null,
      });
    }

    const briefDetailMatch = /^\/api\/v1\/briefs\/([^/]+)$/.exec(path);
    if (method === "GET" && briefDetailMatch !== null) {
      const briefId = decodeURIComponent(briefDetailMatch[1] ?? "");
      const brief = this.briefs.find((b) => b.brief_id === briefId);
      if (brief === undefined) {
        return json(route, 404, { error: "brief_not_found", message: "Brief not found" });
      }
      return json(route, 200, {
        brief,
        round: this.rounds[briefId] ?? null,
        tickets: this.tickets[briefId] ?? [],
        open_cards: this.cards.filter((c) => c.brief_id === briefId && c.status === "open"),
        implement_flow_ledger: this.ledgers[briefId] ?? null,
      });
    }

    return json(route, 404, { error: "not_found", message: `Unhandled mock route: ${method} ${path}` });
  }

  private checkAuth(route: Route, method: string, csrfHeader: string | undefined): boolean {
    if (this.session === null) {
      void json(route, 401, { error: "unauthenticated", message: "Session expired" });
      return false;
    }
    if (method !== "GET" && csrfHeader !== this.session.csrf_token) {
      void json(route, 403, { error: "csrf_token_invalid", message: "Missing or invalid CSRF token" });
      return false;
    }
    return true;
  }
}

async function json(route: Route, status: number, payload: unknown): Promise<void> {
  await route.fulfill({
    status,
    contentType: "application/json",
    body: JSON.stringify(payload),
  });
}
