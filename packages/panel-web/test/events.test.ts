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
  normalizeTicketId,
  SSE_EVENT_NAMES,
  parseFrame,
  ticketStatusFromLedger,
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

  test("normalizes ticket IDs and maps all 5 canonical ledger statuses", () => {
    expect(normalizeTicketId("#01")).toBe("01");
    expect(normalizeTicketId(" 01 ")).toBe("01");
    expect(normalizeTicketId("T-2")).toBe("T-2");
    expect(normalizeTicketId("##01")).toBe("01");
    expect(normalizeTicketId("  ###03 ")).toBe("03");

    expect(ticketStatusFromLedger("done")).toBe("succeeded");
    expect(ticketStatusFromLedger(" RESOLVED ")).toBe("succeeded");
    expect(ticketStatusFromLedger("succeeded")).toBe("succeeded");

    expect(ticketStatusFromLedger("running")).toBe("running");
    expect(ticketStatusFromLedger("Claimed")).toBe("running");
    expect(ticketStatusFromLedger("in_progress")).toBe("running");

    expect(ticketStatusFromLedger("blocked")).toBe("blocked");
    expect(ticketStatusFromLedger("paused")).toBe("blocked");
    expect(ticketStatusFromLedger("ESCALATED")).toBe("blocked");

    expect(ticketStatusFromLedger("failed")).toBe("failed");
    expect(ticketStatusFromLedger("cancelled")).toBe("failed");

    expect(ticketStatusFromLedger("pending")).toBe("pending");
    expect(ticketStatusFromLedger("unrecognized")).toBe("pending");
  });

  test("implement_flow_ledger_updated and implement_flow_completed project ticket statuses in-place with #01/01 normalization and referential stability", () => {
    const initial = {
      ...emptyPanelData(),
      ticketsByBriefId: {
        "brief-1": {
          "01": ticketResponse({ ticket_id: "01", status: "pending" }),
          "#02": ticketResponse({ ticket_id: "#02", status: "pending" }),
          "03": ticketResponse({ ticket_id: "03", status: "pending" }),
          "04": ticketResponse({ ticket_id: "04", status: "pending" }),
          "05": ticketResponse({ ticket_id: "05", status: "running" }),
          "99": ticketResponse({ ticket_id: "99", status: "pending" }),
        },
      },
    };

    const ledgerEvent = {
      type: "implement_flow_ledger_updated" as const,
      data: {
        project_id: "project-1",
        snapshot: {
          brief_id: "brief-1",
          state: "running" as const,
          integration_branch: "panel/brief-1/integration",
          tickets: [
            { ticket_id: "#01", status: "done" },
            { ticket_id: "02", status: "in_progress" },
            { ticket_id: "#03", status: "paused" },
            { ticket_id: "04", status: "cancelled" },
            { ticket_id: "05", status: "unknown_state" },
          ],
          active_summary: "working",
          notes_excerpt: "",
          updated_at_ms: 1_000,
        },
      },
    };

    const afterUpdate = applyEvent(initial, ledgerEvent);
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["01"]?.status).toBe("succeeded");
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["#02"]?.status).toBe("running");
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["03"]?.status).toBe("blocked");
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["04"]?.status).toBe("failed");
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["05"]?.status).toBe("pending");
    // Unmentioned ticket stays intact.
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["99"]?.status).toBe("pending");
    expect(afterUpdate.ticketsByBriefId["brief-1"]?.["99"]).toBe(
      initial.ticketsByBriefId["brief-1"]?.["99"],
    );

    // Same statuses again -> ticketsByBriefId reference stays identical.
    const afterNoop = applyEvent(afterUpdate, ledgerEvent);
    expect(afterNoop.ticketsByBriefId).toBe(afterUpdate.ticketsByBriefId);
    expect(afterNoop.ticketsByBriefId["brief-1"]).toBe(afterUpdate.ticketsByBriefId["brief-1"]);

    // implement_flow_completed also projects ticket statuses in-place.
    const completedEvent = {
      type: "implement_flow_completed" as const,
      data: {
        project_id: "project-1",
        brief_id: "brief-1",
        integration_branch: "panel/brief-1/integration",
        head_commit_sha: "abc1234",
        snapshot: {
          ...ledgerEvent.data.snapshot,
          state: "complete" as const,
          tickets: [
            { ticket_id: "#01", status: "succeeded" },
            { ticket_id: "02", status: "resolved" },
            { ticket_id: "#03", status: "done" },
            { ticket_id: "04", status: "done" },
            { ticket_id: "05", status: "done" },
          ],
          updated_at_ms: 2_000,
        },
      },
    };

    const afterComplete = applyEvent(afterUpdate, completedEvent);
    expect(afterComplete.ticketsByBriefId["brief-1"]?.["01"]?.status).toBe("succeeded");
    expect(afterComplete.ticketsByBriefId["brief-1"]?.["#02"]?.status).toBe("succeeded");
    expect(afterComplete.ticketsByBriefId["brief-1"]?.["03"]?.status).toBe("succeeded");
    expect(afterComplete.ticketsByBriefId["brief-1"]?.["04"]?.status).toBe("succeeded");
    expect(afterComplete.ticketsByBriefId["brief-1"]?.["05"]?.status).toBe("succeeded");
  });

  test("brief_archived preserves rounds, ledgers, tickets, and spec queries", () => {
    const brief = briefSummary({ brief_id: "brief-arch", project_id: "project-1", stage: "accept" });
    const round = {
      round: 1,
      head_commit_sha: "abc1234",
      has_worker_proposal: true,
      mcp_task_id: null,
      has_mcp_proposal: false,
      comparison_report: null,
    };
    const ledger = {
      brief_id: "brief-arch",
      state: "complete" as const,
      integration_branch: "panel/brief-arch/integration",
      tickets: [{ ticket_id: "01", status: "done" }],
      active_summary: "completed",
      notes_excerpt: "notes",
      updated_at_ms: 3_000,
    };
    const tickets = { "01": ticketResponse({ ticket_id: "01", status: "succeeded" }) };
    const queries = [
      {
        query_id: "q1",
        brief_id: "brief-arch",
        question: "Why?",
        answer: "Because.",
        answered_at_ms: 3_100,
      },
    ];

    const initial = {
      ...emptyPanelData(),
      briefsById: { "brief-arch": brief },
      roundsByBriefId: { "brief-arch": round },
      implementFlowLedgersByBriefId: { "brief-arch": ledger },
      ticketsByBriefId: { "brief-arch": tickets },
      specQueriesByBriefId: { "brief-arch": queries },
    };

    const next = applyEvent(initial, {
      type: "brief_archived",
      data: {
        project_id: "project-1",
        brief_id: "brief-arch",
        archived_at_ms: 9_999,
        accepted_mode: "local_merge",
      },
    });

    expect(next.briefsById["brief-arch"]).toBeUndefined();
    expect(next.archivedBriefsById?.["brief-arch"]?.archived_at_ms).toBe(9_999);
    expect(next.archivedBriefsById?.["brief-arch"]?.accepted_mode).toBe("local_merge");
    expect(next.roundsByBriefId["brief-arch"]).toBe(round);
    expect(next.implementFlowLedgersByBriefId["brief-arch"]).toBe(ledger);
    expect(next.ticketsByBriefId["brief-arch"]).toBe(tickets);
    expect(next.specQueriesByBriefId["brief-arch"]).toBe(queries);
  });

  test("parseFrame parses brief_archived accepted_mode when present and omits when absent", () => {
    const tagged = parseFrame(
      "brief_archived",
      JSON.stringify({
        type: "brief_archived",
        data: {
          project_id: "project-1",
          brief_id: "brief-tag",
          archived_at_ms: 12_345,
          accepted_mode: "tag_archive",
        },
      }),
    );
    expect(tagged).toEqual({
      type: "brief_archived",
      data: {
        project_id: "project-1",
        brief_id: "brief-tag",
        archived_at_ms: 12_345,
        accepted_mode: "tag_archive",
      },
    });

    const plain = parseFrame(
      "brief_archived",
      JSON.stringify({
        type: "brief_archived",
        data: {
          project_id: "project-1",
          brief_id: "brief-closed",
          archived_at_ms: 12_346,
        },
      }),
    );
    expect(plain).toEqual({
      type: "brief_archived",
      data: {
        project_id: "project-1",
        brief_id: "brief-closed",
        archived_at_ms: 12_346,
      },
    });
  });
});
