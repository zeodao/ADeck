/**
 * The Hub's SSE frames and the pure reducer that applies them.
 *
 * `panel-hub`'s `web_api::HubEvent` is the wire contract: `#[serde(tag = "type", content = "data")]`,
 * so every frame is `{"type": "attention_card_created", "data": {...}}` published under the same
 * name in the SSE `event:` field. The `data` payloads are M1 domain types, imported from the
 * generated declarations rather than restated here.
 *
 * # One table, not four
 *
 * [`FRAMES`] is the single source of truth for the Hub's frames: each entry validates the payload
 * *and* names its TypeScript type, and both [`HubEvent`] and the subscription list
 * [`SSE_EVENT_NAMES`] are derived from it. Adding a frame the Hub starts publishing is therefore one
 * entry, and it is impossible to end up with a parser the store never subscribes to (or a
 * subscription with no parser).
 *
 * # What this module refuses to invent
 *
 * The Hub emits the eight frames below and nothing else. `docs/specs/m5-panel-web.md` §"Centralized
 * SSE Store" names two more, `acceptance_bundle_ready` and `worker_warning`, and neither has a
 * `HubEvent` variant — but they are not in the same state:
 *
 * * The **`AcceptanceBundle`** has a channel, just not this one. The Hub persists it in
 *   `briefs.acceptance_bundle_json` when it opens the sign-off card, and the console reads it over
 *   REST (`GET /api/v1/briefs/{brief_id}/acceptance-bundle`, `api/client.ts`) while that card is on
 *   screen — see `docs/adr/0008-the-console-reads-persisted-stage-3-4-facts.md` §1.
 * * The **WSL `/mnt/*` warning** still has no channel at all: it exists only as a Worker-local struct
 *   and a daemon log line, so `FleetMonitor` renders no banner rather than a fabricated one
 *   (ADR 0008 §3).
 *
 * Guessing a frame shape here would make the console disagree with the Hub, so both stay absent;
 * the difference is only that the bundle is reachable by another route and the warning is not.
 *
 * Frame names the spec spells differently are accepted as [`EVENT_ALIASES`], so a reader of the spec
 * still finds them; a frame naming nothing the Hub emits is ignored, never guessed at.
 *
 * @see crates/panel-hub/src/web_api.rs (`HubEvent`, `sse_frame`)
 */
import type {
  AgentHeartbeatEvent,
  AttentionCard,
  AttentionKind,
  AttentionResolution,
  SessionEndedEvent,
  Stage2SubState,
  TicketStatus,
  WorkflowStage,
} from "../../../../schemas/typescript/panel-protocol";
import type {
  BriefSummary,
  ProjectResponse,
  QuickBatch,
  RoundResponse,
  TicketResponse,
} from "./hub_rest";
import { isRecord } from "../lib/record";

/**
 * A validator and type declaration in one: it checks the fields the reducer dereferences and returns
 * the typed payload, or `null` when the frame must be dropped.
 */
type FrameParser<T> = (data: Record<string, unknown>) => T | null;

/** Declare a frame's payload type at its validator, so the two cannot drift. */
function frame<T>(parser: FrameParser<T>): FrameParser<T> {
  return parser;
}

/**
 * Every frame `panel-hub` publishes on `GET /api/v1/events/stream`, keyed by its SSE event name.
 *
 * The Hub is the schema authority; each validator checks exactly what the reducer reads, so a
 * truncated frame is dropped instead of writing `undefined` into the state the views render.
 */
const FRAMES = {
  /** A decision request entered the Attention Inbox. */
  attention_card_created: frame<{ card: AttentionCard }>((data) => {
    const card = data["card"];
    if (!isRecord(card) || typeof card["card_id"] !== "string") return null;
    return { card: card as unknown as AttentionCard };
  }),
  /** A decision request was answered. */
  attention_card_resolved: frame<{
    card_id: string;
    card_kind: AttentionKind;
    resolution: AttentionResolution;
  }>((data) => {
    if (typeof data["card_id"] !== "string") return null;
    return {
      card_id: data["card_id"],
      card_kind: data["card_kind"] as AttentionKind,
      resolution: data["resolution"] as AttentionResolution,
    };
  }),
  /** A decision request left the inbox because its round was superseded. */
  attention_card_superseded: frame<{
    card_id: string;
    brief_id: string;
    proposal_round: number | null;
    superseded_at_ms: number;
  }>((data) => {
    if (typeof data["card_id"] !== "string") return null;
    return {
      card_id: data["card_id"],
      brief_id: typeof data["brief_id"] === "string" ? data["brief_id"] : "",
      proposal_round: typeof data["proposal_round"] === "number" ? data["proposal_round"] : null,
      superseded_at_ms: typeof data["superseded_at_ms"] === "number" ? data["superseded_at_ms"] : 0,
    };
  }),
  /** A brief moved inside Stage 2. */
  stage2_substate_changed: frame<{
    brief_id: string;
    project_id: string;
    proposal_round: number;
    from: Stage2SubState;
    to: Stage2SubState;
  }>((data) => {
    if (typeof data["brief_id"] !== "string" || typeof data["to"] !== "string") return null;
    return {
      brief_id: data["brief_id"],
      project_id: typeof data["project_id"] === "string" ? data["project_id"] : "",
      proposal_round: typeof data["proposal_round"] === "number" ? data["proposal_round"] : 1,
      from: data["from"] as Stage2SubState,
      to: data["to"] as Stage2SubState,
    };
  }),
  /** A Stage 3 ticket moved between lifecycle states. */
  ticket_status_changed: frame<{
    brief_id: string;
    ticket_id: string;
    from: TicketStatus;
    to: TicketStatus;
  }>((data) => {
    if (
      typeof data["brief_id"] !== "string" ||
      typeof data["ticket_id"] !== "string" ||
      typeof data["to"] !== "string"
    ) {
      return null;
    }
    return {
      brief_id: data["brief_id"],
      ticket_id: data["ticket_id"],
      from: data["from"] as TicketStatus,
      to: data["to"] as TicketStatus,
    };
  }),
  /** A project advanced to another macro stage. */
  project_stage_changed: frame<{
    project_id: string;
    from: WorkflowStage;
    to: WorkflowStage;
  }>((data) => {
    if (typeof data["project_id"] !== "string" || typeof data["to"] !== "string") return null;
    return {
      project_id: data["project_id"],
      from: data["from"] as WorkflowStage,
      to: data["to"] as WorkflowStage,
    };
  }),
  /** An agent session heartbeat, managed or unmanaged. */
  agent_telemetry: frame<{ heartbeat: AgentHeartbeatEvent }>((data) => {
    const heartbeat = data["heartbeat"];
    if (!isRecord(heartbeat) || typeof heartbeat["session_id"] !== "string") return null;
    return { heartbeat: heartbeat as unknown as AgentHeartbeatEvent };
  }),
  /** An agent session ended, so the fleet monitor drops it. */
  session_ended: frame<{ event: SessionEndedEvent }>((data) => {
    const event = data["event"];
    if (!isRecord(event) || typeof event["session_id"] !== "string") return null;
    return { event: event as unknown as SessionEndedEvent };
  }),
};

/** The event name of every frame the Hub publishes. */
export type HubEventKind = keyof typeof FRAMES;

/** The typed `data` of frame `K`. */
export type HubEventData<K extends HubEventKind> = NonNullable<ReturnType<(typeof FRAMES)[K]>>;

/** Any frame the Hub publishes: `{ type, data }`, discriminated by `type`. */
export type HubEvent = {
  [K in HubEventKind]: { type: K; data: HubEventData<K> };
}[HubEventKind];

/**
 * The frame names `docs/specs/m5-panel-web.md` names differently from the Hub that was built.
 * Accepted so the console and the spec cannot silently disagree about a rename.
 */
export const EVENT_ALIASES: Readonly<Record<string, HubEventKind>> = {
  attention_card_upserted: "attention_card_created",
  stage2_state_changed: "stage2_substate_changed",
  ticket_state_changed: "ticket_status_changed",
  agent_telemetry_updated: "agent_telemetry",
};

/** Every SSE event name the store subscribes to, derived from [`FRAMES`] plus the aliases. */
export const SSE_EVENT_NAMES: readonly string[] = [
  ...Object.keys(FRAMES),
  ...Object.keys(EVENT_ALIASES),
];

/** The normalized state the console renders, keyed for incremental updates. */
export interface PanelData {
  /** Open cards only: the Hub's inbox projection never carries a resolved one. */
  attentionCardsById: Record<string, AttentionCard>;
  quickBatches: QuickBatch[];
  /**
   * Whether the last Quick Batch read failed, so what is on screen may no longer match the Hub.
   * Set by the store and cleared by the next successful read.
   */
  quickBatchesStale: boolean;
  projectsById: Record<string, ProjectResponse>;
  briefsById: Record<string, BriefSummary>;
  /** A brief's Stage 2 round — `round` number, head commit and `comparison_report`. */
  roundsByBriefId: Record<string, RoundResponse>;
  ticketsByBriefId: Record<string, Record<string, TicketResponse>>;
  /** The agent fleet: managed worktree sessions and unmanaged terminal sessions alike. */
  agentFleetById: Record<string, AgentHeartbeatEvent>;
}

/** A console with no Hub state yet. */
export function emptyPanelData(): PanelData {
  return {
    attentionCardsById: {},
    quickBatches: [],
    quickBatchesStale: false,
    projectsById: {},
    briefsById: {},
    roundsByBriefId: {},
    ticketsByBriefId: {},
    agentFleetById: {},
  };
}

/** Whether `event` can change Quick Batch membership, which only the Hub may re-compute. */
export function changesQuickBatches(event: HubEvent): boolean {
  return (
    event.type === "attention_card_created" ||
    event.type === "attention_card_resolved" ||
    event.type === "attention_card_superseded"
  );
}

/**
 * Apply one frame. Returns `data` itself when the frame changes nothing — an unknown brief, a
 * ticket the console has not loaded, a card already gone — so a caller can skip notifying.
 */
export function applyEvent(data: PanelData, event: HubEvent): PanelData {
  switch (event.type) {
    case "attention_card_created": {
      const card = event.data.card;
      return {
        ...data,
        attentionCardsById: { ...data.attentionCardsById, [card.card_id]: card },
      };
    }
    case "attention_card_resolved":
    case "attention_card_superseded": {
      const cardId = event.data.card_id;
      if (data.attentionCardsById[cardId] === undefined) return data;
      const cards = { ...data.attentionCardsById };
      delete cards[cardId];
      return { ...data, attentionCardsById: cards };
    }
    case "stage2_substate_changed": {
      const brief = data.briefsById[event.data.brief_id];
      if (brief === undefined) return data;
      const round = data.roundsByBriefId[event.data.brief_id];
      return {
        ...data,
        briefsById: {
          ...data.briefsById,
          [brief.brief_id]: {
            ...brief,
            stage2_substate: event.data.to,
            active_round: event.data.proposal_round,
          },
        },
        // Keep the round's number with its report, so the Spec Studio reads one round, not a mix.
        roundsByBriefId:
          round === undefined
            ? data.roundsByBriefId
            : {
                ...data.roundsByBriefId,
                [brief.brief_id]: { ...round, round: event.data.proposal_round },
              },
      };
    }
    case "ticket_status_changed": {
      const tickets = data.ticketsByBriefId[event.data.brief_id];
      const ticket = tickets?.[event.data.ticket_id];
      if (tickets === undefined || ticket === undefined) return data;
      return {
        ...data,
        ticketsByBriefId: {
          ...data.ticketsByBriefId,
          [event.data.brief_id]: {
            ...tickets,
            [event.data.ticket_id]: { ...ticket, status: event.data.to },
          },
        },
      };
    }
    case "project_stage_changed": {
      const project = data.projectsById[event.data.project_id];
      if (project === undefined) return data;
      return {
        ...data,
        projectsById: {
          ...data.projectsById,
          [project.project_id]: { ...project, current_stage: event.data.to },
        },
      };
    }
    case "agent_telemetry": {
      const heartbeat = event.data.heartbeat;
      return {
        ...data,
        agentFleetById: { ...data.agentFleetById, [heartbeat.session_id]: heartbeat },
      };
    }
    case "session_ended": {
      const sessionId = event.data.event.session_id;
      if (data.agentFleetById[sessionId] === undefined) return data;
      const fleet = { ...data.agentFleetById };
      delete fleet[sessionId];
      return { ...data, agentFleetById: fleet };
    }
  }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/** Parse one SSE frame. Returns `null` for anything the Hub does not publish, or malformed JSON. */
export function parseFrame(eventName: string, raw: string): HubEvent | null {
  let payload: unknown;
  try {
    payload = JSON.parse(raw) as unknown;
  } catch {
    return null;
  }
  if (!isRecord(payload)) return null;

  const declared = payload["type"];
  const kind = hubEventKind(typeof declared === "string" ? declared : eventName);
  if (kind === null) return null;

  const data = payload["data"];
  if (!isRecord(data)) return null;

  const parsed = FRAMES[kind](data);
  if (parsed === null) return null;
  // One cast, here: `kind` and `parsed` are correlated by `FRAMES`, which TypeScript cannot see
  // through a computed key. Every entry pairs its own payload type with its own validator.
  return { type: kind, data: parsed } as HubEvent;
}

/** Resolve a wire name — the Hub's own or a spec alias — to a frame kind. */
function hubEventKind(name: string): HubEventKind | null {
  if (Object.hasOwn(EVENT_ALIASES, name)) return EVENT_ALIASES[name] ?? null;
  return Object.hasOwn(FRAMES, name) ? (name as HubEventKind) : null;
}
