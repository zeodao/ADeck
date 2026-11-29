import { vi } from "vitest";

/**
 * The deterministic Mock REST + SSE transport behind the view integration seam
 * (`docs/specs/m5-panel-web.md` §Testing Decisions §1).
 *
 * Tests never touch a real network: they script one reply per `METHOD /path`, then assert on what
 * the console actually sent — method, path, JSON body, credentials mode and headers — so a CSRF
 * regression fails as an assertion on the recorded request rather than as a silently-ignored flag.
 */

/** One request the console sent, as the mock Hub observed it. */
export interface RecordedRequest {
  /** Upper-case HTTP method. */
  method: string;
  /** The URL as passed. */
  url: string;
  /** Path plus query string, e.g. `/api/v1/attention-inbox`. */
  path: string;
  /** Headers, lower-cased, so a test can assert `X-CSRF-Token` without case games. */
  headers: Record<string, string>;
  /** Parsed JSON body, when the request carried one. */
  body: unknown;
  /** `init.credentials` — `"same-origin"` on every console request. */
  credentials: string | undefined;
}

/** A scripted reply. */
export interface MockReply {
  /** HTTP status; `200` when omitted. */
  status?: number;
  /** JSON body; omitted for `204`. */
  body?: unknown;
}

/** A scripted route. */
export type RouteHandler = (request: RecordedRequest) => MockReply | Promise<MockReply>;

/** The subset of a `Response` the console reads. */
function jsonResponse(status: number, body: unknown): Response {
  const headers = new Headers({ "content-type": "application/json" });
  if (status === 204 || body === undefined) {
    return new Response(null, { status, headers });
  }
  return new Response(JSON.stringify(body), { status, headers });
}

function headerRecord(headers?: HeadersInit): Record<string, string> {
  const out: Record<string, string> = {};
  if (headers === undefined) return out;
  new Headers(headers).forEach((value, key) => {
    out[key.toLowerCase()] = value;
  });
  return out;
}

function parseBody(raw: BodyInit | null | undefined): unknown {
  if (typeof raw !== "string") return raw;
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return raw;
  }
}

/** A scripted Hub: it answers like the Axum router and records every request. */
export class MockHub {
  /** Every request, in send order. */
  readonly requests: RecordedRequest[] = [];
  private readonly routes = new Map<string, RouteHandler>();

  /** Script `method` + `path` to answer with `handler`. */
  route(method: string, path: string, handler: RouteHandler): this {
    this.routes.set(`${method.toUpperCase()} ${path}`, handler);
    return this;
  }

  /** Script a JSON reply. */
  reply(method: string, path: string, body: unknown, status = 200): this {
    return this.route(method, path, () => ({ status, body }));
  }

  /** Script a Hub error reply: `{ "error": code, "message": … }`, the shape every island shares. */
  fail(method: string, path: string, status: number, code: string, message = code): this {
    return this.reply(method, path, { error: code, message }, status);
  }

  /** Every request recorded for `method` + `path`. */
  requestsTo(method: string, path: string): RecordedRequest[] {
    return this.requests.filter(
      (request) => request.method === method.toUpperCase() && request.path === path,
    );
  }

  /** The most recent request, whatever it was. */
  get lastRequest(): RecordedRequest | undefined {
    return this.requests.at(-1);
  }

  /** `fetch` as the console sees it. */
  readonly fetch = async (
    input: string | URL | Request,
    init?: RequestInit,
  ): Promise<Response> => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    const target = new URL(url, "http://panel.test");
    const record: RecordedRequest = {
      method,
      url,
      path: `${target.pathname}${target.search}`,
      headers: headerRecord(init?.headers),
      body: parseBody(init?.body),
      credentials: init?.credentials,
    };
    this.requests.push(record);

    const handler = this.routes.get(`${record.method} ${record.path}`);
    if (handler === undefined) {
      return jsonResponse(404, {
        error: "not_found",
        message: `no scripted reply for ${record.method} ${record.path}`,
      });
    }
    const reply = await handler(record);
    return jsonResponse(reply.status ?? 200, reply.body);
  };
}

/** One listener an SSE consumer registered. */
type StreamListener = (event: { data: string }) => void;

/**
 * A scriptable `EventSource`.
 *
 * The console drives reconnects itself (so `docs/specs/m5-panel-web.md` §"Centralized SSE Store"
 * holds), which makes the browser global a plain object a test can push frames into.
 */
export class MockEventSource {
  /** The stream URL the console subscribed to. */
  readonly url: string;
  /** `true` once the console called `close()`. */
  closed = false;
  /** Set by the console, fired by [`MockEventSource.fail`]. */
  onerror: ((event?: unknown) => void) | null = null;
  /** Set by the console, fired by [`MockEventSource.open`]. */
  onopen: ((event?: unknown) => void) | null = null;
  private readonly listeners = new Map<string, Set<StreamListener>>();

  constructor(url: string) {
    this.url = url;
  }

  addEventListener(name: string, listener: StreamListener): void {
    const listeners = this.listeners.get(name) ?? new Set<StreamListener>();
    listeners.add(listener);
    this.listeners.set(name, listeners);
  }

  removeEventListener(name: string, listener: StreamListener): void {
    this.listeners.get(name)?.delete(listener);
  }

  /** Fire the frame `event: name` + `data: JSON.stringify(payload)`. */
  emit(name: string, payload: unknown): void {
    const listeners = this.listeners.get(name);
    if (listeners === undefined) return;
    const data = JSON.stringify(payload);
    for (const listener of listeners) listener({ data });
  }

  /** Finish the connection handshake, as the browser would. */
  open(): void {
    this.onopen?.({});
  }

  /** Drop the connection, as the browser would on a socket error. */
  fail(): void {
    this.onerror?.({});
  }

  close(): void {
    this.closed = true;
  }
}

/** The `EventSource` factory the console is given in tests. */
export class MockEventSourceFactory {
  /** Every stream the console opened, in order. */
  readonly instances: MockEventSource[] = [];

  /** The factory to pass to the state store. */
  readonly create = (url: string): MockEventSource => {
    const source = new MockEventSource(url);
    this.instances.push(source);
    return source;
  };

  /** The most recently opened stream. */
  get latest(): MockEventSource | undefined {
    return this.instances.at(-1);
  }

  /** How many streams were opened so far. */
  get opened(): number {
    return this.instances.length;
  }
}

/** One callback the console scheduled. */
export interface ScheduledCallback {
  /** Handle the console holds. */
  id: number;
  /** Delay the console asked for, in milliseconds. */
  delayMs: number;
  /** The callback itself. */
  run: () => void;
}

/**
 * A recording clock: the console's exponential backoff is asserted from what it scheduled, never
 * from wall time.
 */
export class FakeTimers {
  /** Callbacks still pending, in schedule order. */
  scheduled: ScheduledCallback[] = [];
  private nextId = 0;

  /** Pass as the store's `setTimeout`. */
  readonly setTimeout = (run: () => void, delayMs: number): number => {
    const id = ++this.nextId;
    this.scheduled.push({ id, delayMs, run });
    return id;
  };

  /** Pass as the store's `clearTimeout`. */
  readonly clearTimeout = (id: number): void => {
    this.scheduled = this.scheduled.filter((callback) => callback.id !== id);
  };

  /** The delay of the most recently scheduled callback. */
  get lastDelayMs(): number | undefined {
    return this.scheduled.at(-1)?.delayMs;
  }

  /** Run the earliest pending callback and return its delay. */
  async runNext(): Promise<number | undefined> {
    const callback = this.scheduled.shift();
    if (callback === undefined) return undefined;
    callback.run();
    await Promise.resolve();
    return callback.delayMs;
  }
}

/**
 * Wait until `assertion` holds.
 *
 * The store's healing reads are promise-driven, so a test that asserted immediately after an SSE
 * frame would race them; this polls the public state instead of asking the store for a hook that
 * only tests would use.
 */
export function eventually(assertion: () => void, timeoutMs = 1_000): Promise<void> {
  return vi.waitFor(assertion, { timeout: timeoutMs, interval: 5 });
}
