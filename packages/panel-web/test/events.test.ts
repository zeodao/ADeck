/**
 * The frame table's own invariants.
 *
 * `src/api/events.ts` derives the `HubEvent` union, the parsers and the subscription list from one
 * `FRAMES` table, so "parsed but never subscribed" (a store that is silently deaf to a frame) cannot
 * be expressed. These tests pin that property and the deliberate absences that go with it.
 */
import { describe, expect, test } from "vitest";

import { EVENT_ALIASES, SSE_EVENT_NAMES, parseFrame } from "../src/api/events";
import { attentionCard } from "./support/fixtures";

/**
 * The eight frame names `panel-hub`'s `HubEvent` publishes, transcribed from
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
  "agent_telemetry",
  "session_ended",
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

  test("the spec's frames the Hub never publishes are dropped, not invented", () => {
    // `docs/specs/m5-panel-web.md` lists both; `panel-hub::web_api::HubEvent` has no variant for
    // either (`acceptance_bundle_ready` and WSL warnings exist only as Worker events). Inventing a
    // shape here would make the console disagree with the Hub, so M5-T4 needs a Hub-side frame.
    expect(
      parseFrame("acceptance_bundle_ready", JSON.stringify({ type: "acceptance_bundle_ready", data: {} })),
    ).toBeNull();
    expect(parseFrame("worker_warning", JSON.stringify({ type: "worker_warning", data: {} }))).toBeNull();
  });

  test("a frame whose payload is not an object is dropped", () => {
    expect(parseFrame("attention_card_created", JSON.stringify({ type: "attention_card_created" }))).toBeNull();
    expect(parseFrame("attention_card_created", JSON.stringify(["not", "a", "frame"]))).toBeNull();
    expect(parseFrame("attention_card_created", "not json at all")).toBeNull();
  });
});
