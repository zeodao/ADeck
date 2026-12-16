/**
 * The frame table's own invariants.
 *
 * `src/api/events.ts` derives the `HubEvent` union, the parsers and the subscription list from one
 * `FRAMES` table, so "parsed but never subscribed" (a store that is silently deaf to a frame) cannot
 * be expressed. These tests pin that property and the deliberate absences that go with it.
 */
import { describe, expect, test } from "vitest";

import {
  applyEvent,
  briefIdsToRefresh,
  emptyPanelData,
  EVENT_ALIASES,
  SSE_EVENT_NAMES,
  parseFrame,
} from "../src/api/events";
import {
  attentionCard,
  briefSummary,
  projectResponse,
  repoBaselineFacts,
  ticketResponse,
  wslMountWarning,
} from "./support/fixtures";

/**
 * The thirteen frame names `panel-hub`'s `HubEvent` publishes, transcribed from
 * `crates/panel-hub/src/web_api.rs` (`HubEvent::kind`). Deliberate duplication in the *test*: if the
 * Hub gains or renames a frame, this list is where the console notices.
 */
const HUB_FRAME_NAMES = [
  "attention_card_created",
  "attention_card_resolved",
  "attention_card_superseded",
  "stage2_substate_changed",
  "ticket_status_changed",
  "project_stage_changed",
  "project_created",
  "project_synced",
  "baseline_scanned",
  "brief_created",
  "agent_telemetry",
  "session_ended",
  "worker_warning",
] as const;

describe("the Hub's frame table", () => {
  test("every frame the Hub publishes is one the store subscribes to", () => {
    for (const name of HUB_FRAME_NAMES) {
      expect(SSE_EVENT_NAMES).toContain(name);
    }
  });

  test("the alias table is subscribed to and points at a real frame", () => {
    for (const [alias, kind] of Object.entries(EVENT_ALIASES)) {
      expect(SSE_EVENT_NAMES).toContain(alias);
      expect(HUB_FRAME_NAMES).toContain(kind);
    }
    // No duplicated subscriptions, so the store does not parse a frame twice.
    expect(new Set(SSE_EVENT_NAMES).size).toBe(SSE_EVENT_NAMES.length);
  });

  test("an aliased frame parses into the Hub's own frame type", () => {
    const card = attentionCard({ card_id: "card-1" });

    const parsed = parseFrame(
      "attention_card_upserted",
      JSON.stringify({ type: "attention_card_upserted", data: { card } }),
    );

    expect(parsed?.type).toBe("attention_card_created");
    expect(parsed?.data).toEqual({ card });
  });

  test("frames the Hub does not publish (and malformed worker_warning) are dropped, not invented", () => {
    // `AcceptanceBundle` is persisted by the Hub and read over REST (ADR-0008 §1), so
    // `acceptance_bundle_ready` is never published as an SSE frame.
    expect(
      parseFrame("acceptance_bundle_ready", JSON.stringify({ type: "acceptance_bundle_ready", data: {} })),
    ).toBeNull();
    // Truncated `worker_warning` frames are rejected by the validator.
    expect(parseFrame("worker_warning", JSON.stringify({ type: "worker_warning", data: {} }))).toBeNull();
  });

  test("parses Stage 1/2/3 lifecycle frames, retry_count, brief_id, and worker_warning", () => {
    const project = projectResponse({ project_id: "proj-2", name: "auto-synced" });
    expect(
      parseFrame("project_created", JSON.stringify({ type: "project_created", data: { project } })),
    ).toEqual({ type: "project_created", data: { project } });
    expect(
      parseFrame("project_synced", JSON.stringify({ type: "project_synced", data: { project } })),
    ).toEqual({ type: "project_synced", data: { project } });

    const facts = repoBaselineFacts({ project_id: "proj-2", head_commit_sha: "abc1234" });
    expect(
      parseFrame(
        "baseline_scanned",
        JSON.stringify({ type: "baseline_scanned", data: { project_id: "proj-2", facts } }),
      ),
    ).toEqual({ type: "baseline_scanned", data: { project_id: "proj-2", facts } });

    const brief = briefSummary({ brief_id: "brief-2", project_id: "proj-2" });
    expect(
      parseFrame("brief_created", JSON.stringify({ type: "brief_created", data: { brief } })),
    ).toEqual({ type: "brief_created", data: { brief } });

    expect(
      parseFrame(
        "ticket_status_changed",
        JSON.stringify({
          type: "ticket_status_changed",
          data: {
            brief_id: "brief-2",
            ticket_id: "T1",
            from: "verifying_ticket",
            to: "running",
            retry_count: 2,
          },
        }),
      ),
    ).toEqual({
      type: "ticket_status_changed",
      data: {
        brief_id: "brief-2",
        ticket_id: "T1",
        from: "verifying_ticket",
        to: "running",
        retry_count: 2,
      },
    });

    expect(
      parseFrame(
        "project_stage_changed",
        JSON.stringify({
          type: "project_stage_changed",
          data: {
            project_id: "proj-2",
            brief_id: "brief-2",
            from: "specify",
            to: "implement",
          },
        }),
      ),
    ).toEqual({
      type: "project_stage_changed",
      data: {
        project_id: "proj-2",
        brief_id: "brief-2",
        from: "specify",
        to: "implement",
      },
    });

    const warning = wslMountWarning();
    expect(
      parseFrame(
        "worker_warning",
        JSON.stringify({ type: "worker_warning", data: { worker_id: "worker-1", warning } }),
      ),
    ).toEqual({ type: "worker_warning", data: { worker_id: "worker-1", warning } });
  });

  test("a ticket_status_changed for a ticket the console has not loaded schedules that brief's re-read", () => {
    const frame = {
      type: "ticket_status_changed",
      data: {
        brief_id: "brief-2",
        ticket_id: "T-late",
        from: "merging_integration",
        to: "succeeded",
      },
    } as const;

    // No brief, no tickets: the frame must still heal, not be dropped forever.
    expect(briefIdsToRefresh(frame, emptyPanelData())).toEqual(["brief-2"]);

    // The brief is known but the ticket is not (snapshot older than the freeze, or its own read
    // failed once): still heal.
    const briefWithoutTickets = {
      ...emptyPanelData(),
      briefsById: { "brief-2": briefSummary({ brief_id: "brief-2", project_id: "proj-2" }) },
      ticketsByBriefId: { "brief-2": {} },
    };
    expect(briefIdsToRefresh(frame, briefWithoutTickets)).toEqual(["brief-2"]);

    // A ticket the console knows is self-contained: no read follows it.
    const briefWithTicket = {
      ...briefWithoutTickets,
      ticketsByBriefId: {
        "brief-2": { "T-late": ticketResponse({ ticket_id: "T-late" }) },
      },
    };
    expect(briefIdsToRefresh(frame, briefWithTicket)).toEqual([]);
  });

  test("a ticket status outside the known union is stored without throwing", () => {
    const data = emptyPanelData();
    const withTicket = {
      ...data,
      ticketsByBriefId: {
        "brief-2": { T1: ticketResponse({ ticket_id: "T1" }) },
      },
    };
    const unknownStatus = "quantum" as unknown as "running";
    const next = applyEvent(withTicket, {
      type: "ticket_status_changed",
      data: { brief_id: "brief-2", ticket_id: "T1", from: "pending", to: unknownStatus },
    });
    expect(next.ticketsByBriefId["brief-2"]?.T1?.status).toBe("quantum");
  });

  test("a frame whose payload is not an object is dropped", () => {
    expect(parseFrame("attention_card_created", JSON.stringify({ type: "attention_card_created" }))).toBeNull();
    expect(parseFrame("attention_card_created", JSON.stringify(["not", "a", "frame"]))).toBeNull();
    expect(parseFrame("attention_card_created", "not json at all")).toBeNull();
  });
});
