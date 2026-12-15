import { describe, expect, test } from "vitest";

import { ApiError, CSRF_HEADER, PanelClient } from "../src/api/client";
import type { RoundListResponse, RoundResponse } from "../src/api/hub_rest";
import { MockHub } from "./support/mock_transport";

function signedInClient(hub: MockHub, unauthorized: ApiError[] = []): PanelClient {
  const client = new PanelClient({
    fetch: hub.fetch,
    onUnauthorized: (error) => unauthorized.push(error),
  });
  client.setCsrfToken("csrf-token");
  return client;
}

describe("PanelClient rounds API", () => {
  test("listRounds fetches GET /api/v1/briefs/{brief_id}/rounds with credentials and no CSRF header", async () => {
    const payload: RoundListResponse = {
      rounds: [
        {
          round: 1,
          head_commit_sha: "abc1234",
          grill_rounds: 2,
          qa_count: 3,
          has_comparison_report: true,
          outcome: "superseded",
          decision: "reject_and_re_explore",
        },
        {
          round: 2,
          head_commit_sha: "def5678",
          grill_rounds: 1,
          qa_count: 1,
          has_comparison_report: true,
          outcome: "frozen",
          decision: "approve_and_freeze",
        },
      ],
    };
    const hub = new MockHub().reply("GET", "/api/v1/briefs/brief%201/rounds", payload);
    const client = signedInClient(hub);

    const response = await client.listRounds("brief 1");

    expect(response).toEqual(payload);
    const [request] = hub.requestsTo("GET", "/api/v1/briefs/brief%201/rounds");
    expect(request).toBeDefined();
    expect(request?.credentials).toBe("same-origin");
    expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBeUndefined();
  });

  test("getRound fetches GET /api/v1/briefs/{brief_id}/rounds/{round} and parses RoundResponse", async () => {
    const payload: RoundResponse = {
      round: 1,
      head_commit_sha: "abc1234",
      has_worker_proposal: true,
      mcp_task_id: "mcp-1",
      has_mcp_proposal: true,
      comparison_report: null,
      grill_round: 2,
      grill_questions: [],
      grill_ledger: {
        exposed_files: ["src/lib.rs"],
        qa_history: [
          {
            grill_round: 1,
            question_id: "q-1",
            question: "Scope?",
            options: ["A", "B"],
            answer: "A",
          },
        ],
        commander_notes: [],
      },
      domain_doc_draft: null,
    };
    const hub = new MockHub().reply("GET", "/api/v1/briefs/brief-1/rounds/1", payload);
    const client = signedInClient(hub);

    const response = await client.getRound("brief-1", 1);

    expect(response).toEqual(payload);
    const [request] = hub.requestsTo("GET", "/api/v1/briefs/brief-1/rounds/1");
    expect(request).toBeDefined();
    expect(request?.credentials).toBe("same-origin");
  });

  test("listRounds and getRound trigger onUnauthorized on 401 and throw ApiError on 404", async () => {
    const unauthorized: ApiError[] = [];
    const hub = new MockHub()
      .reply("GET", "/api/v1/briefs/b-1/rounds", { error: "unauthorized", message: "login" }, 401)
      .reply("GET", "/api/v1/briefs/b-1/rounds/9", { error: "not_found", message: "missing" }, 404);
    const client = signedInClient(hub, unauthorized);

    await expect(client.listRounds("b-1")).rejects.toThrow(ApiError);
    expect(unauthorized).toHaveLength(1);
    expect(unauthorized[0]?.status).toBe(401);

    await expect(client.getRound("b-1", 9)).rejects.toMatchObject({ status: 404 });
  });
});
