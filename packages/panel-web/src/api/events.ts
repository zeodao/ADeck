/**
 * The Hub's SSE frames and the pure reducer that applies them.
 *
 * `panel-hub`'s `web_api::HubEvent` is the wire contract: `#[serde(tag = "type", content = "data")]`,
 * so every frame is `{"type": "attention_card_created", "data": {...}}` published under the same
 * name in the SSE `event:` field. The `data` payloads are M1 domain types, imported from the
 * generated declarations rather than restated here.
 *
 * Two things this module deliberately does *not* do:
 *
 * * It does not invent events the Hub never emits. `docs/specs/m5-panel-web.md` §"Centralized SSE
 *   Store" lists frame names from before `panel-hub` was built (`attention_card_upserted`,
 *   `agent_telemetry_updated`, `acceptance_bundle_ready`, `worker_warning`); the Hub's own names are
 *   the contract, and the handful of renames are accepted as [`EVENT_ALIASES`] so a reader of the
 *   spec still finds them. A frame naming nothing the Hub emits is ignored, never guessed at.
 * * It does not derive a card's Quick Batch group. `batch_group_id` is a SHA-256 digest the Hub
 *   computes per read (`attention_ranker::batch_group_id`), so the store asks the Hub again instead
 *   of re-implementing the digest in the browser.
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
  TicketResponse,
} from "./hub_rest";

/** A decision request entered the Attention Inbox. */
export interface AttentionCardCreatedFrame {
  type: "attention_card_created";
  data: { card: AttentionCard };
}

/** A decision request was answered. */
export interface AttentionCardResolvedFrame {
  type: "attention_card_resolved";
  data: {
    card_id: string;
    card_kind: AttentionKind;
    resolution: AttentionResolution;
  };
}

/** A decision request left the inbox because its round was superseded. */
export interface AttentionCardSupersededFrame {
  type: "attention_card_superseded";
  data: {
    card_id: string;
    brief_id: string;
    proposal_round: number | null;
    superseded_at_ms: number;
  };
}

/** A brief moved inside Stage 2. */
export interface Stage2SubstateChangedFrame {
  type: "stage2_substate_changed";
  data: {
    brief_id: string;
    project_id: string;
    proposal_round: number;
    from: Stage2SubState;
    to: Stage2SubState;
  };
}

/** A Stage 3 ticket moved between lifecycle states. */
export interface TicketStatusChangedFrame {
  type: "ticket_status_changed";
  data: { brief_id: string; ticket_id: string; from: TicketStatus; to: TicketStatus };
}

/** A project advanced to another macro stage. */
export interface ProjectStageChangedFrame {
  type: "project_stage_changed";
  data: { project_id: string; from: WorkflowStage; to: WorkflowStage };
}

/** An agent session heartbeat, managed or unmanaged. */
export interface AgentTelemetryFrame {
  type: "agent_telemetry";
  data: { heartbeat: AgentHeartbeatEvent };
}

/** An agent session ended, so the fleet monitor drops it. */
export interface SessionEndedFrame {
  type: "session_ended";
  data: { event: SessionEndedEvent };
}

/** Every frame `panel-hub` can publish on `GET /api/v1/events/stream`. */
export type HubEvent =
  | AttentionCardCreatedFrame
  | AttentionCardResolvedFrame
  | AttentionCardSupersededFrame
  | Stage2SubstateChangedFrame
  | TicketStatusChangedFrame
  | ProjectStageChangedFrame
  | AgentTelemetryFrame
  | SessionEndedFrame;

/** The `AttentionCardCreatedFrame` type tag, and the SSE `event:` name behind it. */
type HubEventKind = HubEvent["type"];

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

/** Every SSE event name the store subscribes to: the Hub's own plus the aliases above. */
export const SSE_EVENT_NAMES: readonly string[] = [
  "attention_card_created",
  "attention_card_resolved",
  "attention_card_superseded",
  "stage2_substate_changed",
  "ticket_status_changed",
  "project_stage_changed",
  "agent_telemetry",
  "session_ended",
  ...Object.keys(EVENT_ALIASES),
];

/** The normalized state the console renders, keyed for incremental updates. */
export interface PanelData {
  /** Open cards only: the Hub's inbox projection never carries a resolved one. */
  attentionCardsById: Record<string, AttentionCard>;
  quickBatches: QuickBatch[];
  projectsById: Record<string, ProjectResponse>;
  briefsById: Record<string, BriefSummary>;
  ticketsByBriefId: Record<string, Record<string, TicketResponse>>;
  fleetById: Record<string, AgentHeartbeatEvent>;
}

/** A console with no Hub state yet. */
export function emptyPanelData(): PanelData {
  return {
    attentionCardsById: {},
    quickBatches: [],
    projectsById: {},
    briefsById: {},
    ticketsByBriefId: {},
    fleetById: {},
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
        fleetById: { ...data.fleetById, [heartbeat.session_id]: heartbeat },
      };
    }
    case "session_ended": {
      const sessionId = event.data.event.session_id;
      if (data.fleetById[sessionId] === undefined) return data;
      const fleet = { ...data.fleetById };
      delete fleet[sessionId];
      return { ...data, fleetById: fleet };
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
  const name = typeof declared === "string" ? declared : eventName;
  const kind = Object.hasOwn(EVENT_ALIASES, name) ? EVENT_ALIASES[name] : name;
  if (!isHubEventKind(kind)) return null;

  const data = payload["data"];
  if (!isRecord(data)) return null;
  return PARSERS[kind](data);
}

function isHubEventKind(value: string | undefined): value is HubEventKind {
  return value !== undefined && Object.hasOwn(PARSERS, value);
}

/**
 * One parser per frame kind.
 *
 * The Hub is the schema authority; these check exactly the fields the reducer dereferences, so a
 * truncated frame is dropped instead of writing `undefined` into the state the views render.
 */
const PARSERS: Record<HubEventKind, (data: Record<string, unknown>) => HubEvent | null> = {
  attention_card_created: (data) => {
    const card = data["card"];
    if (!isRecord(card) || typeof card["card_id"] !== "string") return null;
    return { type: "attention_card_created", data: { card: card as unknown as AttentionCard } };
  },
  attention_card_resolved: (data) => {
    if (typeof data["card_id"] !== "string") return null;
    return {
      type: "attention_card_resolved",
      data: {
        card_id: data["card_id"],
        card_kind: data["card_kind"] as AttentionKind,
        resolution: data["resolution"] as AttentionResolution,
      },
    };
  },
  attention_card_superseded: (data) => {
    if (typeof data["card_id"] !== "string") return null;
    return {
      type: "attention_card_superseded",
      data: {
        card_id: data["card_id"],
        brief_id: typeof data["brief_id"] === "string" ? data["brief_id"] : "",
        proposal_round: typeof data["proposal_round"] === "number" ? data["proposal_round"] : null,
        superseded_at_ms:
          typeof data["superseded_at_ms"] === "number" ? data["superseded_at_ms"] : 0,
      },
    };
  },
  stage2_substate_changed: (data) => {
    if (typeof data["brief_id"] !== "string" || typeof data["to"] !== "string") return null;
    return {
      type: "stage2_substate_changed",
      data: {
        brief_id: data["brief_id"],
        project_id: typeof data["project_id"] === "string" ? data["project_id"] : "",
        proposal_round: typeof data["proposal_round"] === "number" ? data["proposal_round"] : 1,
        from: data["from"] as Stage2SubState,
        to: data["to"] as Stage2SubState,
      },
    };
  },
  ticket_status_changed: (data) => {
    if (
      typeof data["brief_id"] !== "string" ||
      typeof data["ticket_id"] !== "string" ||
      typeof data["to"] !== "string"
    ) {
      return null;
    }
    return {
      type: "ticket_status_changed",
      data: {
        brief_id: data["brief_id"],
        ticket_id: data["ticket_id"],
        from: data["from"] as TicketStatus,
        to: data["to"] as TicketStatus,
      },
    };
  },
  project_stage_changed: (data) => {
    if (typeof data["project_id"] !== "string" || typeof data["to"] !== "string") return null;
    return {
      type: "project_stage_changed",
      data: {
        project_id: data["project_id"],
        from: data["from"] as WorkflowStage,
        to: data["to"] as WorkflowStage,
      },
    };
  },
  agent_telemetry: (data) => {
    const heartbeat = data["heartbeat"];
    if (!isRecord(heartbeat) || typeof heartbeat["session_id"] !== "string") return null;
    return {
      type: "agent_telemetry",
      data: { heartbeat: heartbeat as unknown as AgentHeartbeatEvent },
    };
  },
  session_ended: (data) => {
    const event = data["event"];
    if (!isRecord(event) || typeof event["session_id"] !== "string") return null;
    return { type: "session_ended", data: { event: event as unknown as SessionEndedEvent } };
  },
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}
