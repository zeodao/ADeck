import { describe, expect, test } from "vitest";

import {
  lastReachedStage,
  parseHash,
  serializeRoute,
  stageIndex,
  type Route,
} from "../src/lib/router";
import { attentionCard, briefSummary } from "./support/fixtures";

describe("hash router", () => {
  test("parses empty and unknown hashes as fallback to #/inbox", () => {
    for (const raw of ["", "#", "#/", "#/does/not/exist", "#/p/p1/b/b1/invalid"]) {
      const parsed = parseHash(raw);
      expect(parsed.isFallback).toBe(true);
      expect(parsed.route).toEqual({ kind: "inbox", filterBriefId: null });
    }
  });

  test("parses and serializes every route in the spec table", () => {
    const cases: [string, Route][] = [
      ["#/inbox", { kind: "inbox", filterBriefId: null }],
      ["#/inbox?brief=brief-42", { kind: "inbox", filterBriefId: "brief-42" }],
      ["#/fleet", { kind: "fleet" }],
      ["#/tokens", { kind: "tokens" }],
      ["#/p/proj-1/new", { kind: "new-brief", projectId: "proj-1" }],
      ["#/p/proj-1/b/brief-1", { kind: "brief-redirect", projectId: "proj-1", briefId: "brief-1" }],
      [
        "#/p/proj-1/b/brief-1/discuss",
        { kind: "brief-workspace", projectId: "proj-1", briefId: "brief-1", stage: "discuss", round: null },
      ],
      [
        "#/p/proj-1/b/brief-1/specify",
        { kind: "brief-workspace", projectId: "proj-1", briefId: "brief-1", stage: "specify", round: null },
      ],
      [
        "#/p/proj-1/b/brief-1/specify?round=3",
        { kind: "brief-workspace", projectId: "proj-1", briefId: "brief-1", stage: "specify", round: 3 },
      ],
      [
        "#/p/proj-1/b/brief-1/implement",
        { kind: "brief-workspace", projectId: "proj-1", briefId: "brief-1", stage: "implement", round: null },
      ],
      [
        "#/p/proj-1/b/brief-1/accept",
        { kind: "brief-workspace", projectId: "proj-1", briefId: "brief-1", stage: "accept", round: null },
      ],
    ];

    for (const [hash, expected] of cases) {
      const parsed = parseHash(hash);
      expect(parsed.isFallback).toBe(false);
      expect(parsed.route).toEqual(expected);
      expect(serializeRoute(parsed.route)).toBe(hash);
    }
  });

  test("ignores invalid or non-specify round query params", () => {
    expect(parseHash("#/p/p1/b/b1/specify?round=0").route).toEqual({
      kind: "brief-workspace",
      projectId: "p1",
      briefId: "b1",
      stage: "specify",
      round: null,
    });
    expect(parseHash("#/p/p1/b/b1/implement?round=2").route).toEqual({
      kind: "brief-workspace",
      projectId: "p1",
      briefId: "b1",
      stage: "implement",
      round: null,
    });
  });

  test("derives lastReachedStage for active and cancelled briefs", () => {
    expect(lastReachedStage(briefSummary({ stage: "discuss" }))).toBe("discuss");
    expect(lastReachedStage(briefSummary({ stage: "specify" }))).toBe("specify");
    expect(lastReachedStage(briefSummary({ stage: "implement" }))).toBe("implement");
    expect(lastReachedStage(briefSummary({ stage: "accept" }))).toBe("accept");

    const cancelled = briefSummary({
      brief_id: "b-cancelled",
      stage: "cancelled",
    });
    expect(lastReachedStage(cancelled)).toBe("specify");
    expect(lastReachedStage(cancelled, { ticketCount: 2 })).toBe("implement");
    expect(
      lastReachedStage(
        briefSummary({ brief_id: "b-frozen", stage: "cancelled", stage2_substate: "spec_frozen" }),
      ),
    ).toBe("implement");
    expect(lastReachedStage(cancelled, { hasAcceptanceBundle: true, ticketCount: 2 })).toBe("accept");
    expect(
      lastReachedStage(cancelled, {
        cards: [attentionCard({ brief_id: "b-cancelled", kind: "stage4_sign_off" })],
      }),
    ).toBe("accept");
  });

  test("orders workspace stages monotonically", () => {
    expect(stageIndex("discuss")).toBeLessThan(stageIndex("specify"));
    expect(stageIndex("specify")).toBeLessThan(stageIndex("implement"));
    expect(stageIndex("implement")).toBeLessThan(stageIndex("accept"));
  });
});
