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
 * The Hub persists the Stage 4 `AcceptanceBundle` in `briefs.acceptance_bundle_json` when it opens
 * the sign-off card, and the console reads it over REST
 * (`GET /api/v1/briefs/{brief_id}/acceptance-bundle`, `api/client.ts`) while that card is on screen
 * (ADR 0008 §1), so `acceptance_bundle_ready` stays absent rather than guessed at.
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
  ImplementFlowLedgerSnapshot,
  RepoBaselineFacts,
  SessionEndedEvent,
  SpecQueryResult,
  Stage2SubState,
  TicketStatus,
  WorkflowStage,
  WslMountWarningEvent,
} from "../../../../schemas/typescript/panel-protocol";
import type {
  AcceptedMode,
  BriefSummary,
  ProjectResponse,
  QuickBatch,
  RoundResponse,
  TicketResponse,
} from "./hub_rest";
import { isRecord } from "../lib/record";

/** A Worker-reported environment warning, retaining its originating `worker_id` (ADR-0008 §3). */
export interface WorkerWarningEntry extends WslMountWarningEvent {
  worker_id: string;
}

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
    brief_id?: string | null;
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
    retry_count?: number;
  }>((data) => {
    if (
      typeof data["brief_id"] !== "string" ||
      typeof data["ticket_id"] !== "string" ||
      typeof data["to"] !== "string"
    ) {
      return null;
    }
    const base = {
      brief_id: data["brief_id"],
      ticket_id: data["ticket_id"],
      from: data["from"] as TicketStatus,
      to: data["to"] as TicketStatus,
    };
    return typeof data["retry_count"] === "number"
      ? { ...base, retry_count: data["retry_count"] }
      : base;
  }),
  /** A project or brief advanced to another macro stage. */
  project_stage_changed: frame<{
    project_id: string;
    brief_id?: string;
    from: WorkflowStage;
    to: WorkflowStage;
  }>((data) => {
    if (typeof data["project_id"] !== "string" || typeof data["to"] !== "string") return null;
    const base = {
      project_id: data["project_id"],
      from: data["from"] as WorkflowStage,
      to: data["to"] as WorkflowStage,
    };
    return typeof data["brief_id"] === "string" ? { ...base, brief_id: data["brief_id"] } : base;
  }),
  /** A project was manually created through the Web console. */
  project_created: frame<{ project: ProjectResponse }>((data) => {
    const project = data["project"];
    if (!isRecord(project) || typeof project["project_id"] !== "string") return null;
    return { project: project as unknown as ProjectResponse };
  }),
  /** A Worker synchronized or rebound a project definition. */
  project_synced: frame<{ project: ProjectResponse }>((data) => {
    const project = data["project"];
    if (!isRecord(project) || typeof project["project_id"] !== "string") return null;
    return { project: project as unknown as ProjectResponse };
  }),
  /** A project's Stage 1 repository baseline was scanned by its Worker. */
  baseline_scanned: frame<{ project_id: string; facts: RepoBaselineFacts }>((data) => {
    const facts = data["facts"];
    if (
      typeof data["project_id"] !== "string" ||
      !isRecord(facts) ||
      typeof facts["head_commit_sha"] !== "string"
    ) {
      return null;
    }
    return {
      project_id: data["project_id"],
      facts: facts as unknown as RepoBaselineFacts,
    };
  }),
  /** A Stage 1 `RequirementBrief` was frozen and entered Stage 2. */
  brief_created: frame<{ brief: BriefSummary }>((data) => {
    const brief = data["brief"];
    if (
      !isRecord(brief) ||
      typeof brief["brief_id"] !== "string" ||
      typeof brief["project_id"] !== "string"
    ) {
      return null;
    }
    return { brief: brief as unknown as BriefSummary };
  }),
  /** A stopped `RequirementBrief` was soft-archived and hidden from active views. */
  brief_archived: frame<{
    project_id: string;
    brief_id: string;
    archived_at_ms: number;
    accepted_mode?: AcceptedMode | null;
  }>((data) => {
    if (
      typeof data["project_id"] !== "string" ||
      typeof data["brief_id"] !== "string" ||
      typeof data["archived_at_ms"] !== "number"
    ) {
      return null;
    }
    const rawMode = data["accepted_mode"];
    const acceptedMode: AcceptedMode | null | undefined =
      rawMode === "local_merge" || rawMode === "tag_archive"
        ? rawMode
        : rawMode === null
          ? null
          : undefined;
    return {
      project_id: data["project_id"],
      brief_id: data["brief_id"],
      archived_at_ms: data["archived_at_ms"],
      ...(acceptedMode !== undefined ? { accepted_mode: acceptedMode } : {}),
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
  /** A Worker reported an environment warning (e.g. WSL `/mnt/<drive>` 9P mount, ADR-0008 §3). */
  worker_warning: frame<{ worker_id: string; warning: WslMountWarningEvent }>((data) => {
    const warning = data["warning"];
    if (
      typeof data["worker_id"] !== "string" ||
      !isRecord(warning) ||
      typeof warning["code"] !== "string" ||
      typeof warning["repo_path"] !== "string"
    ) {
      return null;
    }
    return {
      worker_id: data["worker_id"],
      warning: warning as unknown as WslMountWarningEvent,
    };
  }),
  /** A read-only `SpecQuery` `pi` session answered a Commander question. */
  spec_query_answered: frame<{ project_id: string; result: SpecQueryResult }>((data) => {
    const result = data["result"];
    if (
      typeof data["project_id"] !== "string" ||
      !isRecord(result) ||
      typeof result["query_id"] !== "string" ||
      typeof result["brief_id"] !== "string" ||
      typeof result["answer"] !== "string" ||
      (result["error"] !== undefined &&
        result["error"] !== null &&
        typeof result["error"] !== "string")
    ) {
      return null;
    }
    return {
      project_id: data["project_id"],
      result: result as unknown as SpecQueryResult,
    };
  }),
  /** Stage 3 `/pi-matt-implement-flow` ledger snapshot updated. */
  implement_flow_ledger_updated: frame<{
    project_id: string;
    snapshot: ImplementFlowLedgerSnapshot;
  }>((data) => {
    const snapshot = data["snapshot"];
    if (
      typeof data["project_id"] !== "string" ||
      !isRecord(snapshot) ||
      typeof snapshot["brief_id"] !== "string" ||
      typeof snapshot["state"] !== "string"
    ) {
      return null;
    }
    return {
      project_id: data["project_id"],
      snapshot: snapshot as unknown as ImplementFlowLedgerSnapshot,
    };
  }),
  /** Stage 3 `/pi-matt-implement-flow` completed on `panel/<brief_id>/integration`. */
  implement_flow_completed: frame<{
    project_id: string;
    brief_id: string;
    integration_branch: string;
    head_commit_sha: string;
    snapshot: ImplementFlowLedgerSnapshot;
  }>((data) => {
    const snapshot = data["snapshot"];
    if (
      typeof data["project_id"] !== "string" ||
      typeof data["brief_id"] !== "string" ||
      !isRecord(snapshot) ||
      typeof snapshot["brief_id"] !== "string" ||
      typeof snapshot["state"] !== "string"
    ) {
      return null;
    }
    return {
      project_id: data["project_id"],
      brief_id: data["brief_id"],
      integration_branch:
        typeof data["integration_branch"] === "string" ? data["integration_branch"] : "",
      head_commit_sha: typeof data["head_commit_sha"] === "string" ? data["head_commit_sha"] : "",
      snapshot: snapshot as unknown as ImplementFlowLedgerSnapshot,
    };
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
  /** Archived briefs retained for read-only viewing when "Show archived" is enabled. */
  archivedBriefsById?: Record<string, BriefSummary>;
  /** A brief's Stage 2 round — `round` number, head commit and `comparison_report`. */
  roundsByBriefId: Record<string, RoundResponse>;
  ticketsByBriefId: Record<string, Record<string, TicketResponse>>;
  /** The agent fleet: managed worktree sessions and unmanaged terminal sessions alike. */
  agentFleetById: Record<string, AgentHeartbeatEvent>;
  /** Worker-reported environment warnings (e.g. WSL `/mnt/<drive>` 9P mounts). */
  workerWarnings: WorkerWarningEntry[];
  /** Latest Stage 3 `/pi-matt-implement-flow` ledger snapshot per brief. */
  implementFlowLedgersByBriefId: Record<string, ImplementFlowLedgerSnapshot>;
  /** Persisted read-only `SpecQuery` Q&A history per brief, oldest first. */
  specQueriesByBriefId: Record<string, SpecQueryResult[]>;
}

/** A console with no Hub state yet. */
export function emptyPanelData(): PanelData {
  return {
    attentionCardsById: {},
    quickBatches: [],
    quickBatchesStale: false,
    projectsById: {},
    briefsById: {},
    archivedBriefsById: {},
    roundsByBriefId: {},
    ticketsByBriefId: {},
    agentFleetById: {},
    workerWarnings: [],
    implementFlowLedgersByBriefId: {},
    specQueriesByBriefId: {},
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
 * Whether `event` changes the project list or a project's Stage 1 baseline, so the store should
 * re-read `GET /api/v1/projects`.
 */
export function refreshesProjects(event: HubEvent): boolean {
  return (
    event.type === "baseline_scanned" ||
    event.type === "project_synced" ||
    event.type === "project_created"
  );
}

/**
 * Which brief details (`GET /api/v1/briefs/{brief_id}`) `event` requires re-reading so
 * `ComparisonReport` updates (including Round 2+) and newly frozen `TicketSpec`s land live.
 *
 * Stage 3 ticket events participate too: a `ticket_status_changed` naming a ticket (or brief) the
 * console has not loaded — because the snapshot predated the freeze, or its own read failed once —
 * must heal the projection instead of being dropped forever, so it re-reads the brief through the
 * same deduplicated queue as every other trigger.
 */
export function briefIdsToRefresh(event: HubEvent, data: PanelData): string[] {
  switch (event.type) {
    case "stage2_substate_changed":
      return [event.data.brief_id];
    case "ticket_status_changed": {
      const tickets = data.ticketsByBriefId[event.data.brief_id];
      return tickets?.[event.data.ticket_id] === undefined ? [event.data.brief_id] : [];
    }
    case "brief_created":
      return [event.data.brief.brief_id];
    case "attention_card_created":
      return event.data.card.kind === "stage2_spec_gate" && event.data.card.brief_id
        ? [event.data.card.brief_id]
        : [];
    case "project_stage_changed":
      if (event.data.to !== "implement") return [];
      if (event.data.brief_id !== undefined) return [event.data.brief_id];
      return Object.values(data.briefsById)
        .filter((brief) => brief.project_id === event.data.project_id)
        .map((brief) => brief.brief_id);
    default:
      return [];
  }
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
      const nextRound =
        round === undefined
          ? undefined
          : round.round !== event.data.proposal_round
            ? { ...round, round: event.data.proposal_round, comparison_report: null }
            : round;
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
        // Keep the round's number aligned with its report, clearing any prior round's stale report
        // until the live brief refresh returns the new round's detail.
        roundsByBriefId:
          nextRound === undefined
            ? data.roundsByBriefId
            : {
                ...data.roundsByBriefId,
                [brief.brief_id]: nextRound,
              },
      };
    }
    case "ticket_status_changed": {
      const tickets = data.ticketsByBriefId[event.data.brief_id];
      const ticket = tickets?.[event.data.ticket_id];
      // An unknown ticket changes nothing here — but `briefIdsToRefresh` schedules the brief's
      // re-read, so the frame heals the projection instead of being dropped forever.
      if (tickets === undefined || ticket === undefined) return data;
      const updatedTicket: TicketResponse =
        event.data.retry_count === undefined
          ? { ...ticket, status: event.data.to }
          : { ...ticket, status: event.data.to, retry_count: event.data.retry_count };
      return {
        ...data,
        ticketsByBriefId: {
          ...data.ticketsByBriefId,
          [event.data.brief_id]: {
            ...tickets,
            [event.data.ticket_id]: updatedTicket,
          },
        },
      };
    }
    case "project_stage_changed": {
      const project = data.projectsById[event.data.project_id];
      const brief =
        event.data.brief_id === undefined ? undefined : data.briefsById[event.data.brief_id];
      if (project === undefined && brief === undefined) return data;
      return {
        ...data,
        projectsById:
          project === undefined
            ? data.projectsById
            : {
                ...data.projectsById,
                [project.project_id]: { ...project, current_stage: event.data.to },
              },
        briefsById:
          brief === undefined
            ? data.briefsById
            : {
                ...data.briefsById,
                [brief.brief_id]: { ...brief, stage: event.data.to },
              },
      };
    }
    case "project_created":
    case "project_synced": {
      const project = event.data.project;
      return {
        ...data,
        projectsById: { ...data.projectsById, [project.project_id]: project },
      };
    }
    case "baseline_scanned": {
      const project = data.projectsById[event.data.project_id];
      if (project === undefined) return data;
      return {
        ...data,
        projectsById: {
          ...data.projectsById,
          [project.project_id]: {
            ...project,
            baseline_commit_sha: event.data.facts.head_commit_sha,
            baseline_facts: event.data.facts,
          },
        },
      };
    }
    case "brief_created": {
      const brief = event.data.brief;
      return {
        ...data,
        briefsById: { ...data.briefsById, [brief.brief_id]: brief },
      };
    }
    case "brief_archived": {
      const briefId = event.data.brief_id;
      const existing = data.briefsById[briefId];
      if (existing === undefined) return data;
      const briefsById = { ...data.briefsById };
      delete briefsById[briefId];
      const archivedBriefsById = {
        ...(data.archivedBriefsById ?? {}),
        [briefId]: {
          ...existing,
          archived_at_ms: event.data.archived_at_ms,
          ...(event.data.accepted_mode !== undefined
            ? { accepted_mode: event.data.accepted_mode }
            : {}),
        },
      };
      // Preserve historical rounds, ledgers, tickets, and spec queries so an open workspace
      // transitions smoothly in-place to read-only archived mode without flicker or data loss.
      return {
        ...data,
        briefsById,
        archivedBriefsById,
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
    case "worker_warning": {
      const entry: WorkerWarningEntry = {
        ...event.data.warning,
        worker_id: event.data.worker_id,
      };
      const existingIndex = data.workerWarnings.findIndex(
        (item) =>
          item.worker_id === entry.worker_id &&
          item.code === entry.code &&
          item.repo_path === entry.repo_path,
      );
      const nextWarnings =
        existingIndex === -1
          ? [...data.workerWarnings, entry]
          : data.workerWarnings.map((item, idx) => (idx === existingIndex ? entry : item));
      return {
        ...data,
        workerWarnings: nextWarnings,
      };
    }
    case "spec_query_answered": {
      const result = event.data.result;
      const existing = data.specQueriesByBriefId[result.brief_id] ?? [];
      const index = existing.findIndex((item) => item.query_id === result.query_id);
      const nextList =
        index === -1
          ? [...existing, result]
          : existing.map((item, idx) => (idx === index ? result : item));
      return {
        ...data,
        specQueriesByBriefId: {
          ...data.specQueriesByBriefId,
          [result.brief_id]: nextList,
        },
      };
    }
    case "implement_flow_ledger_updated":
    case "implement_flow_completed": {
      const snapshot = event.data.snapshot;
      const currentTickets = data.ticketsByBriefId[snapshot.brief_id];
      const nextTickets = projectLedgerTickets(currentTickets, snapshot);
      const ticketsByBriefId =
        nextTickets !== currentTickets && nextTickets !== undefined
          ? { ...data.ticketsByBriefId, [snapshot.brief_id]: nextTickets }
          : data.ticketsByBriefId;
      return {
        ...data,
        implementFlowLedgersByBriefId: {
          ...data.implementFlowLedgersByBriefId,
          [snapshot.brief_id]: snapshot,
        },
        ticketsByBriefId,
      };
    }
  }
}

// ---------------------------------------------------------------------------
// Realtime DAG ticket projection
// ---------------------------------------------------------------------------

/** Normalize a ticket ID for matching ledger rows against DAG tickets (handles `#01` / `##01` vs `01`). */
export function normalizeTicketId(raw: string): string {
  return raw.trim().replace(/^#+/, "");
}

/**
 * Map an implement-flow ledger status string onto the canonical Stage 3 `TicketStatus`.
 * Mirrors `panel-hub::web_api::ticket_status_from_ledger`.
 */
export function ticketStatusFromLedger(status: string): TicketStatus {
  switch (status.trim().toLowerCase()) {
    case "done":
    case "resolved":
    case "succeeded":
      return "succeeded";
    case "running":
    case "claimed":
    case "in_progress":
      return "running";
    case "blocked":
    case "paused":
    case "escalated":
      return "blocked";
    case "failed":
    case "cancelled":
      return "failed";
    default:
      return "pending";
  }
}

/**
 * Project `snapshot.tickets` onto `currentTickets` in place.
 * Returns the exact same object reference when no ticket status changes.
 */
export function projectLedgerTickets(
  currentTickets: Record<string, TicketResponse> | undefined,
  snapshot: ImplementFlowLedgerSnapshot,
): Record<string, TicketResponse> | undefined {
  if (currentTickets === undefined || !snapshot.tickets || snapshot.tickets.length === 0) {
    return currentTickets;
  }
  const statusByNormalizedId = new Map<string, TicketStatus>();
  for (const row of snapshot.tickets) {
    statusByNormalizedId.set(normalizeTicketId(row.ticket_id), ticketStatusFromLedger(row.status));
  }

  let changed = false;
  const next: Record<string, TicketResponse> = {};
  for (const [key, ticket] of Object.entries(currentTickets)) {
    const projected = statusByNormalizedId.get(normalizeTicketId(ticket.ticket_id));
    if (projected !== undefined && ticket.status !== projected) {
      next[key] = { ...ticket, status: projected };
      changed = true;
    } else {
      next[key] = ticket;
    }
  }
  return changed ? next : currentTickets;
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
