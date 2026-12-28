/**
 * The REST seam: `docs/specs/m5-panel-web.md` ticket M5-T1's second acceptance criterion —
 * "mutating requests automatically include session credentials and the `X-CSRF-Token` header;
 * `401 Unauthorized` responses redirect cleanly to the login screen".
 */
import { describe, expect, test } from "vitest";

import {
  ApiError,
  CSRF_HEADER,
  EVENT_STREAM_PATH,
  PanelClient,
  buildQuestionAnswers,
} from "../src/api/client";
import type { IssueWorkerTokenResponse, WorkerTokenList } from "../src/api/hub_rest";
import { MockHub } from "./support/mock_transport";

const LOGIN_PATH = "/api/v1/auth/login";
const LOGOUT_PATH = "/api/v1/auth/logout";
const SESSION_PATH = "/api/v1/auth/session";
const TOKENS_PATH = "/api/v1/admin/worker-tokens";
const INBOX_PATH = "/api/v1/attention-inbox";

/** A client over `hub`, already holding the CSRF token a login would have handed it. */
function signedInClient(hub: MockHub, unauthorized: ApiError[] = []): PanelClient {
  const client = new PanelClient({
    fetch: hub.fetch,
    onUnauthorized: (error) => unauthorized.push(error),
  });
  client.setCsrfToken("csrf-from-login");
  return client;
}

describe("PanelClient", () => {
  test("mutating requests carry same-origin credentials and the X-CSRF-Token header", async () => {
    const hub = new MockHub().reply("POST", "/api/v1/attention-inbox/card-1/resolve", {
      card_id: "card-1",
      chosen_option_id: "approve",
      resolved_card_ids: ["card-1"],
      dispatched_ticket_ids: [],
    });
    const client = signedInClient(hub);

    await client.resolveCard("card-1", {
      chosen_option_id: "approve",
      open_question_answers: [],
      note: "go",
    });

    const [request] = hub.requestsTo("POST", "/api/v1/attention-inbox/card-1/resolve");
    expect(request).toBeDefined();
    expect(request?.credentials).toBe("same-origin");
    expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-from-login");
    expect(request?.body).toMatchObject({ chosen_option_id: "approve", note: "go" });
  });

  test("POST and DELETE mutations both carry the CSRF header", async () => {
    const hub = new MockHub()
      .reply("DELETE", `${TOKENS_PATH}/worker-1`, { worker_id: "worker-1", revoked_at_ms: 7 })
      .reply("POST", "/api/v1/projects", { project_id: "project-1", name: "panel" });
    const client = signedInClient(hub);

    await client.revokeWorkerToken("worker-1");
    await client.createProject({ name: "panel" });

    for (const request of hub.requests) {
      expect(request.credentials).toBe("same-origin");
      expect(request.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-from-login");
    }
  });

  test("reads carry credentials but no CSRF header, which is for mutations only", async () => {
    const hub = new MockHub().reply("GET", INBOX_PATH, {
      cards: [],
      batches: [],
      generated_at_ms: 1,
    });
    const client = signedInClient(hub);

    await client.inbox();

    const [request] = hub.requestsTo("GET", INBOX_PATH);
    expect(request?.credentials).toBe("same-origin");
    expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBeUndefined();
  });

  test("a 401 on a session read reports the expiry so the console can show the login screen", async () => {
    const hub = new MockHub().fail("GET", INBOX_PATH, 401, "unauthenticated");
    const expired: ApiError[] = [];
    const client = signedInClient(hub, expired);

    const error = await client.inbox().catch((caught: unknown) => caught);

    expect(error).toBeInstanceOf(ApiError);
    expect((error as ApiError).status).toBe(401);
    expect((error as ApiError).code).toBe("unauthenticated");
    expect(expired).toHaveLength(1);
    expect(client.csrfToken).toBe("csrf-from-login");
  });

  test("a 401 from login is bad credentials, not an expired session", async () => {
    const hub = new MockHub().fail("POST", LOGIN_PATH, 401, "invalid_credentials");
    const expired: ApiError[] = [];
    const client = signedInClient(hub, expired);

    const error = await client
      .login({ username: "commander", password: "wrong" })
      .catch((caught: unknown) => caught);

    expect((error as ApiError).code).toBe("invalid_credentials");
    expect(expired).toEqual([]);
  });

  test("the Hub's stable error code and message survive the round trip", async () => {
    const hub = new MockHub().fail(
      "POST",
      TOKENS_PATH,
      409,
      "worker_name_taken",
      "a live worker already holds that name",
    );
    const client = signedInClient(hub);

    const error = await client
      .issueWorkerToken({ name: "work-wsl-01" })
      .catch((caught: unknown) => caught);

    expect(error).toBeInstanceOf(ApiError);
    expect((error as ApiError).status).toBe(409);
    expect((error as ApiError).code).toBe("worker_name_taken");
    expect((error as ApiError).message).toBe("a live worker already holds that name");
  });

  test("login adopts the CSRF token the Hub returned so the next mutation is authorised", async () => {
    const hub = new MockHub()
      .reply("POST", LOGIN_PATH, {
        user_id: "user-1",
        username: "commander",
        csrf_token: "csrf-from-login",
        expires_at_ms: 1_700_000_000_000,
      })
      .reply("POST", LOGOUT_PATH, { status: "logged_out" });
    const client = new PanelClient({ fetch: hub.fetch });

    const session = await client.login({ username: "commander", password: "correct horse" });
    expect(session.username).toBe("commander");
    expect(client.csrfToken).toBe("csrf-from-login");
    expect(hub.requestsTo("POST", LOGIN_PATH)[0]?.headers[CSRF_HEADER.toLowerCase()]).toBeUndefined();

    await client.logout();
    expect(hub.requestsTo("POST", LOGOUT_PATH)[0]?.headers[CSRF_HEADER.toLowerCase()]).toBe(
      "csrf-from-login",
    );
    expect(client.csrfToken).toBeNull();
  });

  test("a reloaded tab recovers its CSRF token from the session endpoint", async () => {
    const hub = new MockHub().reply("GET", SESSION_PATH, {
      user_id: "user-1",
      username: "commander",
      csrf_token: "csrf-after-reload",
      expires_at_ms: 1_700_000_000_000,
    });
    const client = new PanelClient({ fetch: hub.fetch });

    const session = await client.currentSession();

    expect(session.csrf_token).toBe("csrf-after-reload");
    expect(client.csrfToken).toBe("csrf-after-reload");
  });

  test("issuing a Node Token returns the plaintext that the Hub never exposes again", async () => {
    const issued: IssueWorkerTokenResponse = {
      worker_id: "worker-1",
      name: "work-wsl-01",
      node_token: "pnl_node_abc123",
      issued_at_ms: 42,
    };
    const hub = new MockHub().reply("POST", TOKENS_PATH, issued, 201);
    const client = signedInClient(hub);

    const token = await client.issueWorkerToken({ name: "work-wsl-01" });

    expect(token).toEqual(issued);
    expect(hub.requestsTo("POST", TOKENS_PATH)[0]?.body).toEqual({ name: "work-wsl-01" });
  });

  test("the token console reads Worker liveness from last_seen_at_ms", async () => {
    const list: WorkerTokenList = {
      workers: [
        {
          worker_id: "worker-1",
          name: "work-wsl-01",
          last_seen_at_ms: 1_000,
          last_ack_seq_id: 5,
          status: "active",
          revoked_at_ms: null,
        },
      ],
    };
    const hub = new MockHub().reply("GET", TOKENS_PATH, list);
    const client = signedInClient(hub);

    const workers = await client.workerTokens();

    expect(workers.workers[0]?.last_seen_at_ms).toBe(1_000);
    expect(hub.requestsTo("GET", TOKENS_PATH)[0]?.headers[CSRF_HEADER.toLowerCase()]).toBeUndefined();
  });

  test("worker ids are path-encoded, so an id cannot escape its route", async () => {
    const hub = new MockHub().reply(
      "DELETE",
      `${TOKENS_PATH}/worker%2F..%2Fauth`,
      { worker_id: "worker/../auth", revoked_at_ms: 9 },
      200,
    );
    const client = signedInClient(hub);

    await client.revokeWorkerToken("worker/../auth");

    expect(hub.requestsTo("DELETE", `${TOKENS_PATH}/worker%2F..%2Fauth`)).toHaveLength(1);
  });

  test("Commander selections become the wire's open-question answers", () => {
    const questions = [
      { question_id: "q1", question: "which store?", options: ["sqlite", "postgres"], mandatory: true },
      { question_id: "q2", question: "which runtime?", options: ["node", "deno"], mandatory: true },
    ];

    expect(buildQuestionAnswers(questions, { q2: "deno" })).toEqual([
      { question_id: "q2", answer: "deno" },
    ]);
    // An answer for a question the report never asked is never sent.
    expect(buildQuestionAnswers(questions, { q9: "nope" })).toEqual([]);
  });

  test("the live stream is the Hub's /api/v1/events/stream", () => {
    const client = new PanelClient({ fetch: new MockHub().fetch });

    expect(EVENT_STREAM_PATH).toBe("/api/v1/events/stream");
    expect(client.eventStreamUrl()).toBe("/api/v1/events/stream");
    expect(
      new PanelClient({ fetch: new MockHub().fetch, baseUrl: "https://panel.example" }).eventStreamUrl(),
    ).toBe("https://panel.example/api/v1/events/stream");
  });

  test("listSessions reads GET /api/v1/sessions with optional worker_id filter and no CSRF header", async () => {
    const session = {
      session_id: "sess-1",
      worker_id: "worker-1",
      managed: true,
      state: "running",
      active_tool: "bash",
      cwd: "<REPO_ROOT>",
      reported_at_ms: 42,
    };
    const hub = new MockHub()
      .reply("GET", "/api/v1/sessions", { sessions: [session] })
      .reply("GET", "/api/v1/sessions?worker_id=worker%2F1", { sessions: [session] });
    const client = signedInClient(hub);

    const all = await client.listSessions();
    expect(all.sessions).toEqual([session]);
    expect(hub.requestsTo("GET", "/api/v1/sessions")[0]?.headers[CSRF_HEADER.toLowerCase()]).toBeUndefined();

    const filtered = await client.listSessions("worker/1");
    expect(filtered.sessions).toEqual([session]);
    expect(hub.requestsTo("GET", "/api/v1/sessions?worker_id=worker%2F1")).toHaveLength(1);
  });

  test("abortSession and injectSessionFeedback POST with CSRF token and path-encoded session id", async () => {
    const hub = new MockHub()
      .reply("POST", "/api/v1/sessions/sess%2F1/feedback", {
        session_id: "sess/1",
        worker_id: "worker-1",
        cmd_id: "cmd-fb-1",
      })
      .reply("POST", "/api/v1/sessions/sess%2F1/abort", {
        session_id: "sess/1",
        worker_id: "worker-1",
        cmd_id: "cmd-ab-1",
      });
    const client = signedInClient(hub);

    const fb = await client.injectSessionFeedback("sess/1", "focus on unit tests");
    expect(fb).toEqual({ session_id: "sess/1", worker_id: "worker-1", cmd_id: "cmd-fb-1" });
    const [fbReq] = hub.requestsTo("POST", "/api/v1/sessions/sess%2F1/feedback");
    expect(fbReq?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-from-login");
    expect(fbReq?.credentials).toBe("same-origin");
    expect(fbReq?.body).toEqual({ message: "focus on unit tests" });

    const ab = await client.abortSession("sess/1", "operator requested");
    expect(ab).toEqual({ session_id: "sess/1", worker_id: "worker-1", cmd_id: "cmd-ab-1" });
    const [abReq] = hub.requestsTo("POST", "/api/v1/sessions/sess%2F1/abort");
    expect(abReq?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-from-login");
    expect(abReq?.body).toEqual({ reason: "operator requested" });
  });

  test("rebindProjectWorker PATCHes /api/v1/projects/{project_id} with CSRF token", async () => {
    const hub = new MockHub().reply("PATCH", "/api/v1/projects/proj%2F1", {
      project_id: "proj/1",
      name: "panel",
      worker_id: "worker-2",
      current_stage: "discuss",
      baseline_commit_sha: null,
      baseline_facts: null,
    });
    const client = signedInClient(hub);

    const updated = await client.rebindProjectWorker("proj/1", "worker-2");

    expect(updated.worker_id).toBe("worker-2");
    const [req] = hub.requestsTo("PATCH", "/api/v1/projects/proj%2F1");
    expect(req?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-from-login");
    expect(req?.credentials).toBe("same-origin");
    expect(req?.body).toEqual({ worker_id: "worker-2" });
  });

  test("listBriefs appends ?include_archived=true only when requested", async () => {
    const hub = new MockHub()
      .reply("GET", "/api/v1/projects/proj-1/briefs", [])
      .reply("GET", "/api/v1/projects/proj-1/briefs?include_archived=true", []);
    const client = signedInClient(hub);

    await client.listBriefs("proj-1");
    await client.listBriefs("proj-1", { includeArchived: true });

    expect(hub.requestsTo("GET", "/api/v1/projects/proj-1/briefs")).toHaveLength(1);
    expect(
      hub.requestsTo("GET", "/api/v1/projects/proj-1/briefs?include_archived=true"),
    ).toHaveLength(1);
  });
});
