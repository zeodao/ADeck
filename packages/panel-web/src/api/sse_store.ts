/**
 * The live console state: one SSE subscription plus the read-through snapshot that heals it.
 *
 * # Why a store and not a query cache
 *
 * `panel-hub` publishes *deltas* (`docs/specs/m5-panel-web.md` §"Centralized SSE Store"): a card was
 * created, a ticket moved to `MergingIntegration`, an agent heartbeat arrived. The console keeps
 * those in the normalized maps that section names — `attentionCardsById`, `projectsById`,
 * `briefsById`, `ticketsByBriefId`, `agentFleetById` and `workerWarnings` — so an update is a map
 * write and the views re-read one record instead of re-fetching a page. `roundsByBriefId` holds the
 * Stage 2 round (`round` number, head commit, `comparison_report`) that the Spec Studio reads.
 *
 * # Snapshot healing and live Stage 1 → 4 sync
 *
 * A browser's `EventSource` can drop a socket at any time, and the Hub drops frames for a subscriber
 * that has gone away rather than stalling a writer (`web_api::event_stream`). So on every
 * (re)connect the store re-reads `GET /api/v1/attention-inbox`, `GET /api/v1/projects` (plus each
 * project's briefs, rounds and tickets), and `GET /api/v1/sessions` (healing any `session_ended`
 * missed while offline, ADR-0008 §4).
 *
 * Between reconnects, frames whose server-side transition creates richer persisted projections
 * (`stage2_substate_changed`, `brief_created`, `project_stage_changed` to `implement`,
 * `attention_card_created` for `stage2_spec_gate`, `baseline_scanned`, `project_synced`,
 * `project_created`) trigger targeted REST refreshes (`GET /api/v1/briefs/{id}` or
 * `GET /api/v1/projects`) so every Stage 1 → 2 → 3 → 4 transition updates live without reloads.
 * A `ticket_status_changed` naming a ticket the console has not loaded triggers the same refresh:
 * the projection must heal instead of dropping Stage 3 frames forever.
 *
 * # Ordering, reconnect races, and logout isolation
 *
 * The stream is opened *before* the snapshot is read, and frames that land while the snapshot is in
 * flight are buffered and replayed on top of it. Every connection owns a monotonically increasing
 * `generation` plus its `EventSourceLike` instance: if `onerror` fires mid-`loadSnapshot()`, or if
 * `disconnect()` runs on logout, any in-flight snapshot or background refresh from an older
 * generation is discarded and can never flip `connection` back to `"live"` or repopulate wiped
 * state.
 *
 * @see docs/specs/m5-panel-web.md §"Implementation Decisions §1. Architecture & State Management"
 */
import {
  ApiError,
  PanelClient,
  type AgentHeartbeatEvent,
  type AttentionCard,
  type ImplementFlowLedgerSnapshot,
  type SpecQueryResult,
} from "./client";
import {
  applyEvent,
  briefIdsToRefresh,
  changesQuickBatches,
  emptyPanelData,
  parseFrame,
  refreshesProjects,
  SSE_EVENT_NAMES,
  type PanelData,
} from "./events";
import type { AcceptedMode, AgentSessionResponse, BriefSummary, TicketResponse } from "./hub_rest";
import { isBriefArchived } from "../lib/brief_archive";

/** Where the subscription stands. */
export type ConnectionState = "idle" | "connecting" | "live" | "reconnecting";

/** Everything the views render, as one immutable snapshot. */
export interface PanelState extends PanelData {
  /** Where the subscription stands. */
  connection: ConnectionState;
  /** When the last full snapshot was read, in Unix milliseconds; `null` before the first one. */
  snapshotAtMs: number | null;
  /** Monotonic per-brief version bumped whenever round-list-affecting events arrive. */
  roundListsVersionByBriefId?: Record<string, number>;
}

/** The part of a browser `EventSource` the store uses, so a test can supply its own. */
export interface EventSourceLike {
  addEventListener(name: string, listener: (event: { data: string }) => void): void;
  close(): void;
  onerror: ((event?: unknown) => void) | null;
  onopen?: ((event?: unknown) => void) | null;
}

/** The first retry delay, in milliseconds. */
export const DEFAULT_BACKOFF_BASE_MS = 1_000;

/** The retry-delay ceiling, in milliseconds. */
export const DEFAULT_BACKOFF_MAX_MS = 30_000;

/** What the store needs to run. */
export interface SseStoreOptions {
  /** The REST client the snapshot is read through. */
  client: PanelClient;
  /** `EventSource` factory; `globalThis.EventSource` by default. */
  createEventSource?: (url: string) => EventSourceLike;
  /** Timer injection, for tests. */
  setTimeout?: (run: () => void, delayMs: number) => number;
  clearTimeout?: (id: number) => void;
  /** First retry delay. */
  backoffBaseMs?: number;
  /** Retry-delay ceiling. */
  backoffMaxMs?: number;
  /** Clock for `snapshotAtMs`. */
  now?: () => number;
}

/** The console's live state store. */
export class SseStore {
  private readonly client: PanelClient;
  private readonly createEventSource: (url: string) => EventSourceLike;
  private readonly schedule: (run: () => void, delayMs: number) => number;
  private readonly cancel: (id: number) => void;
  private readonly backoffBaseMs: number;
  private readonly backoffMaxMs: number;
  private readonly clock: () => number;

  private state: PanelState;
  private readonly listeners = new Set<() => void>();
  private source: EventSourceLike | null = null;
  private connectPromise: Promise<void> | null = null;
  private disconnected = true;
  private generation = 0;
  private attempts = 0;
  private retryTimer: number | null = null;
  private buffering: { name: string; raw: string }[] | null = null;
  private inboxRefresh: Promise<void> | null = null;
  private inboxRefreshQueued = false;
  private projectsRefresh: Promise<void> | null = null;
  private projectsRefreshQueued = false;
  private readonly briefRefreshes = new Map<string, Promise<boolean>>();
  private readonly briefRefreshQueued = new Set<string>();
  /** Consecutive failed re-reads per brief, driving the retry backoff. */
  private readonly briefRefreshRetries = new Map<string, number>();
  /** Pending retry timers per brief, cancelled on disconnect/reconnect. */
  private readonly briefRetryTimers = new Map<string, number>();

  constructor(options: SseStoreOptions) {
    this.client = options.client;
    this.createEventSource =
      options.createEventSource ??
      ((url) => new globalThis.EventSource(url) as unknown as EventSourceLike);
    this.schedule =
      options.setTimeout ?? ((run, delayMs) => globalThis.setTimeout(run, delayMs) as unknown as number);
    this.cancel = options.clearTimeout ?? ((id) => globalThis.clearTimeout(id));
    this.backoffBaseMs = options.backoffBaseMs ?? DEFAULT_BACKOFF_BASE_MS;
    this.backoffMaxMs = options.backoffMaxMs ?? DEFAULT_BACKOFF_MAX_MS;
    this.clock = options.now ?? (() => Date.now());
    this.state = {
      ...emptyPanelData(),
      connection: "idle",
      snapshotAtMs: null,
      roundListsVersionByBriefId: {},
    };
  }

  /** The current snapshot. Identity is stable until something actually changes. */
  getState(): PanelState {
    return this.state;
  }

  /** Listen for changes. Returns the unsubscribe function `useSyncExternalStore` expects. */
  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  /**
   * Transition a brief into `archivedBriefsById` locally (e.g. after archiving),
   * preserving its rounds, ledgers, tickets, and spec queries for read-only viewing.
   */
  markBriefArchivedLocally(
    briefId: string,
    archivedAtMs?: number,
    acceptedMode?: AcceptedMode | null,
  ): void {
    const existing = this.state.briefsById[briefId];
    if (existing === undefined) return;
    const next = applyEvent(this.state, {
      type: "brief_archived",
      data: {
        project_id: existing.project_id,
        brief_id: briefId,
        archived_at_ms: archivedAtMs ?? existing.archived_at_ms ?? this.clock(),
        ...(acceptedMode !== undefined ? { accepted_mode: acceptedMode } : {}),
      },
    });
    if (next !== this.state) {
      this.state = { ...this.state, ...next };
      this.notify();
    }
  }

  /**
   * Fetch archived briefs on demand for the given projects (`?include_archived=true`)
   * and merge them into `archivedBriefsById`.
   */
  async loadArchivedBriefs(projectIds: readonly string[]): Promise<void> {
    if (this.disconnected || projectIds.length === 0) return;
    const generation = this.generation;
    const fetchedArchived: BriefSummary[] = [];

    for (const projectId of projectIds) {
      try {
        const list = await this.client.listBriefs(projectId, { includeArchived: true });
        for (const brief of list) {
          if (isBriefArchived(brief)) {
            fetchedArchived.push(brief);
          }
        }
      } catch (error) {
        if (error instanceof ApiError && error.isUnauthenticated) throw error;
        // Skip individual project errors so other visible projects still load.
      }
      if (this.disconnected || this.generation !== generation) return;
    }

    if (fetchedArchived.length === 0) return;
    const existing = this.state.archivedBriefsById ?? {};
    let changed = false;
    const nextArchived: Record<string, BriefSummary> = { ...existing };
    for (const brief of fetchedArchived) {
      const prev = existing[brief.brief_id];
      if (
        prev === undefined ||
        prev.archived_at_ms !== brief.archived_at_ms ||
        prev.accepted_at_ms !== brief.accepted_at_ms ||
        prev.accepted_mode !== brief.accepted_mode ||
        prev.stage !== brief.stage ||
        prev.active_round !== brief.active_round
      ) {
        nextArchived[brief.brief_id] = brief;
        changed = true;
      }
    }
    if (!changed) return;
    this.state = {
      ...this.state,
      archivedBriefsById: nextArchived,
    };
    this.notify();
  }

  /** Fetch one brief's detail (`GET /api/v1/briefs/{brief_id}`), including archived read-only briefs. */
  async loadBriefDetail(briefId: string): Promise<void> {
    if (this.disconnected || briefId === "") return;
    await this.refreshBrief(briefId, this.generation);
  }

  /** Re-read `GET /api/v1/projects` immediately on user request (e.g. Stage 1 baseline refresh). */
  async refreshProjectsNow(): Promise<void> {
    if (this.disconnected) return;
    const generation = this.generation;
    if (this.projectsRefresh !== null) {
      await this.projectsRefresh;
    }
    const projects = await this.client.projects();
    if (this.disconnected || this.generation !== generation) return;
    this.state = {
      ...this.state,
      projectsById: keyById(projects, (project) => project.project_id),
    };
    this.notify();
  }

  /** Open the stream and read the snapshot. Idempotent while a connection is up. */
  connect(): Promise<void> {
    if (this.source !== null) return this.connectPromise ?? Promise.resolve();
    if (this.connectPromise !== null) return this.connectPromise;
    const promise = this.establish().finally(() => {
      if (this.connectPromise === promise) this.connectPromise = null;
    });
    this.connectPromise = promise;
    return promise;
  }

  private async establish(): Promise<void> {
    const generation = ++this.generation;
    this.disconnected = false;
    if (this.retryTimer !== null) {
      this.cancel(this.retryTimer);
      this.retryTimer = null;
    }
    this.setConnection("connecting");
    this.buffering = [];
    const openedSource = this.openStream();

    try {
      await this.loadSnapshot(generation, openedSource);
    } catch (error) {
      if (this.disconnected || this.generation !== generation || this.source !== openedSource) {
        return;
      }
      if (error instanceof ApiError && error.isUnauthenticated) {
        // The session is gone; the client already told the shell. Retrying would just 401 again.
        this.disconnect();
        return;
      }
      this.retry();
      return;
    }
    if (this.disconnected || this.generation !== generation || this.source !== openedSource) {
      return;
    }

    const buffered = this.buffering ?? [];
    this.buffering = null;
    for (const frame of buffered) this.apply(frame.name, frame.raw);
    if (this.disconnected || this.generation !== generation || this.source !== openedSource) {
      return;
    }

    this.attempts = 0;
    this.setConnection("live");
  }

  /** Close the stream, cancel pending retries, ignore in-flight reads, and wipe all state. */
  disconnect(): void {
    this.disconnected = true;
    this.generation += 1;
    this.connectPromise = null;
    this.closeStream();
    this.buffering = null;
    this.inboxRefreshQueued = false;
    this.projectsRefreshQueued = false;
    this.briefRefreshQueued.clear();
    this.cancelBriefRetryTimers();
    if (this.retryTimer !== null) {
      this.cancel(this.retryTimer);
      this.retryTimer = null;
    }
    this.attempts = 0;
    this.state = {
      ...emptyPanelData(),
      connection: "idle",
      snapshotAtMs: null,
      roundListsVersionByBriefId: {},
    };
    this.notify();
  }

  private cancelBriefRetryTimers(): void {
    for (const timer of this.briefRetryTimers.values()) this.cancel(timer);
    this.briefRetryTimers.clear();
    this.briefRefreshRetries.clear();
  }

  // -------------------------------------------------------------------------
  // Stream
  // -------------------------------------------------------------------------

  private openStream(): EventSourceLike {
    const source = this.createEventSource(this.client.eventStreamUrl());
    this.source = source;
    for (const name of SSE_EVENT_NAMES) {
      source.addEventListener(name, (event) => {
        if (this.source !== source) return;
        this.onFrame(name, event.data);
      });
    }
    source.onerror = () => {
      // A replaced or already-closed stream must not drive the retry loop.
      if (this.source !== source) return;
      this.retry();
    };
    return source;
  }

  private closeStream(): void {
    const source = this.source;
    this.source = null;
    if (source !== null) {
      source.onerror = null;
      source.close();
    }
  }

  private onFrame(name: string, raw: string): void {
    if (this.buffering !== null) {
      this.buffering.push({ name, raw });
      return;
    }
    this.apply(name, raw);
  }

  private apply(name: string, raw: string): void {
    const event = parseFrame(name, raw);
    if (event === null) return;
    const next = applyEvent(this.state, event);
    if (next !== this.state) {
      this.state = { ...this.state, ...next };
      this.notify();
    }
    if (changesQuickBatches(event)) this.refreshInboxSoon();
    if (refreshesProjects(event)) this.refreshProjectsSoon();
    for (const briefId of briefIdsToRefresh(event, this.state)) {
      this.refreshBriefSoon(briefId);
    }
  }

  private retry(): void {
    if (this.disconnected) return;
    this.generation += 1;
    this.connectPromise = null;
    this.closeStream();
    this.buffering = null;
    this.inboxRefreshQueued = false;
    this.projectsRefreshQueued = false;
    this.briefRefreshQueued.clear();
    this.cancelBriefRetryTimers();
    if (this.retryTimer !== null) {
      this.cancel(this.retryTimer);
      this.retryTimer = null;
    }
    this.setConnection("reconnecting");
    const delay = Math.min(this.backoffBaseMs * 2 ** this.attempts, this.backoffMaxMs);
    this.attempts += 1;
    this.retryTimer = this.schedule(() => {
      this.retryTimer = null;
      void this.connect();
    }, delay);
  }

  // -------------------------------------------------------------------------
  // Reads
  // -------------------------------------------------------------------------

  /**
   * Read every projection the Hub serves, then replace the state that read owns — including
   * `GET /api/v1/sessions` so reconnects heal missed `session_ended` events (ADR-0008 §4).
   */
  private async loadSnapshot(generation: number, openedSource: EventSourceLike): Promise<void> {
    const inbox = await this.client.inbox();
    const projects = await this.client.projects();

    const briefsById: Record<string, BriefSummary> = {};
    const roundsByBriefId: PanelState["roundsByBriefId"] = {};
    const ticketsByBriefId: Record<string, Record<string, TicketResponse>> = {};
    const implementFlowLedgersByBriefId: Record<string, ImplementFlowLedgerSnapshot> = {};
    const specQueriesByBriefId: Record<string, SpecQueryResult[]> = {};
    for (const project of projects) {
      const detail = await this.client.project(project.project_id);
      for (const brief of detail.briefs) {
        briefsById[brief.brief_id] = brief;
        // One unreadable brief (an archived brief's 404, a transient 5xx) degrades to its summary
        // instead of failing the whole snapshot; a later reconnect or ticket frame re-reads it.
        try {
          const briefDetail = await this.client.brief(brief.brief_id);
          briefsById[brief.brief_id] = briefDetail.brief;
          if (briefDetail.round !== null) roundsByBriefId[brief.brief_id] = briefDetail.round;
          ticketsByBriefId[brief.brief_id] = keyById(briefDetail.tickets, (ticket) => ticket.ticket_id);
          if (briefDetail.implement_flow_ledger != null) {
            implementFlowLedgersByBriefId[brief.brief_id] = briefDetail.implement_flow_ledger;
          }
          if (briefDetail.spec_queries && briefDetail.spec_queries.length > 0) {
            specQueriesByBriefId[brief.brief_id] = briefDetail.spec_queries;
          }
        } catch (error) {
          if (error instanceof ApiError && error.isUnauthenticated) throw error;
        }
      }
    }

    let agentFleetById: Record<string, AgentHeartbeatEvent>;
    try {
      const sessionList = await this.client.listSessions();
      agentFleetById = keyById(
        sessionList.sessions.map(sessionToHeartbeat),
        (heartbeat) => heartbeat.session_id,
      );
    } catch (error) {
      if (error instanceof ApiError && error.isUnauthenticated) throw error;
      if (!(error instanceof ApiError && error.status === 404)) throw error;
      agentFleetById = this.state.agentFleetById;
    }

    if (this.disconnected || this.generation !== generation || this.source !== openedSource) {
      return;
    }

    this.state = {
      ...this.state,
      attentionCardsById: keyById(inbox.cards, (card) => card.card_id),
      quickBatches: inbox.batches,
      quickBatchesStale: false,
      projectsById: keyById(projects, (project) => project.project_id),
      briefsById,
      roundsByBriefId,
      ticketsByBriefId,
      implementFlowLedgersByBriefId,
      specQueriesByBriefId,
      agentFleetById,
      snapshotAtMs: this.clock(),
    };
    this.notify();
  }

  /** Re-read the inbox, the only authority on which cards are open and how they batch. */
  private refreshInboxSoon(): void {
    if (this.disconnected) return;
    if (this.inboxRefresh !== null) {
      this.inboxRefreshQueued = true;
      return;
    }
    const generation = this.generation;
    this.inboxRefresh = this.refreshInbox(generation).finally(() => {
      this.inboxRefresh = null;
      if (!this.disconnected && this.generation === generation && this.inboxRefreshQueued) {
        this.inboxRefreshQueued = false;
        this.refreshInboxSoon();
      }
    });
  }

  private async refreshInbox(generation: number): Promise<void> {
    try {
      const inbox = await this.client.inbox();
      if (this.disconnected || this.generation !== generation) return;
      this.state = {
        ...this.state,
        attentionCardsById: keyById(inbox.cards, (card) => card.card_id),
        quickBatches: inbox.batches,
        quickBatchesStale: false,
      };
    } catch {
      if (this.disconnected || this.generation !== generation) return;
      // The card itself is already applied; only the grouping is unconfirmed, and the state says so.
      // A `401` has already reached the shell through `onUnauthorized`, and the next reconnect
      // re-reads everything.
      if (this.state.quickBatchesStale) return;
      this.state = { ...this.state, quickBatchesStale: true };
    }
    this.notify();
  }

  /** Re-read `GET /api/v1/projects` when a Worker registers/syncs a project or scans its baseline. */
  private refreshProjectsSoon(): void {
    if (this.disconnected) return;
    if (this.projectsRefresh !== null) {
      this.projectsRefreshQueued = true;
      return;
    }
    const generation = this.generation;
    this.projectsRefresh = this.refreshProjects(generation).finally(() => {
      this.projectsRefresh = null;
      if (!this.disconnected && this.generation === generation && this.projectsRefreshQueued) {
        this.projectsRefreshQueued = false;
        this.refreshProjectsSoon();
      }
    });
  }

  private async refreshProjects(generation: number): Promise<void> {
    try {
      const projects = await this.client.projects();
      if (this.disconnected || this.generation !== generation) return;
      this.state = {
        ...this.state,
        projectsById: keyById(projects, (project) => project.project_id),
      };
      this.notify();
    } catch {
      // Transient read errors heal on the next frame or reconnect; a `401` already reached the shell.
    }
  }

  /**
   * Re-read `GET /api/v1/briefs/{brief_id}` so `ComparisonReport` (including Round 2+ updates) and
   * newly frozen `TicketSpec`s land live with zero manual reload.
   */
  private refreshBriefSoon(briefId: string): void {
    if (this.disconnected || briefId === "") return;
    if (this.briefRefreshes.has(briefId)) {
      this.briefRefreshQueued.add(briefId);
      return;
    }
    const generation = this.generation;
    const task = this.refreshBrief(briefId, generation).finally(() => {
      if (this.briefRefreshes.get(briefId) === task) {
        this.briefRefreshes.delete(briefId);
      }
      if (
        !this.disconnected &&
        this.generation === generation &&
        this.briefRefreshQueued.delete(briefId)
      ) {
        this.refreshBriefSoon(briefId);
      }
    });
    this.briefRefreshes.set(briefId, task);
  }

  private async refreshBrief(briefId: string, generation: number): Promise<boolean> {
    try {
      const detail = await this.client.brief(briefId);
      if (this.disconnected || this.generation !== generation) return true;
      const current = this.state.briefsById[briefId];
      // Do not let an older-round HTTP response regress a brief that already advanced via SSE.
      if (current !== undefined && detail.brief.active_round < current.active_round) {
        return true;
      }

      const nextRounds = { ...this.state.roundsByBriefId };
      if (detail.round !== null) {
        nextRounds[briefId] = detail.round;
      } else {
        delete nextRounds[briefId];
      }

      const nextLedgers = { ...this.state.implementFlowLedgersByBriefId };
      if (detail.implement_flow_ledger != null) {
        nextLedgers[briefId] = detail.implement_flow_ledger;
      } else {
        delete nextLedgers[briefId];
      }

      const nextQueries = { ...this.state.specQueriesByBriefId };
      if (detail.spec_queries !== undefined) {
        nextQueries[briefId] = detail.spec_queries;
      }

      const isArchived = isBriefArchived(detail.brief);
      const nextBriefs = { ...this.state.briefsById };
      const nextArchived = { ...(this.state.archivedBriefsById ?? {}) };
      if (isArchived) {
        delete nextBriefs[briefId];
        nextArchived[briefId] = detail.brief;
      } else if (nextArchived[briefId] !== undefined) {
        // Never let a stale non-archived GET response resurrect a brief already archived locally or via SSE.
        delete nextBriefs[briefId];
      } else {
        nextBriefs[briefId] = detail.brief;
      }

      this.state = {
        ...this.state,
        briefsById: nextBriefs,
        archivedBriefsById: nextArchived,
        roundsByBriefId: nextRounds,
        ticketsByBriefId: {
          ...this.state.ticketsByBriefId,
          [briefId]: keyById(detail.tickets, (ticket) => ticket.ticket_id),
        },
        implementFlowLedgersByBriefId: nextLedgers,
        specQueriesByBriefId: nextQueries,
        roundListsVersionByBriefId: {
          ...this.state.roundListsVersionByBriefId,
          [briefId]: (this.state.roundListsVersionByBriefId?.[briefId] ?? 0) + 1,
        },
      };
      this.briefRefreshRetries.delete(briefId);
      this.notify();
      return true;
    } catch (error) {
      // A `401` has already reached the shell through `onUnauthorized`.
      if (error instanceof ApiError && error.isUnauthenticated) return false;
      if (error instanceof ApiError && error.status === 404) {
        // The brief is gone (archived): there is nothing left to heal, so no retry.
        this.briefRefreshRetries.delete(briefId);
        return false;
      }
      // A transient failure must stay healable: schedule a backoff retry instead of swallowing
      // the error — the projection this read owns would otherwise never come back.
      this.scheduleBriefRetry(briefId, generation);
      return false;
    }
  }

  /** Schedule one retry of a failed brief re-read, with the connection's backoff curve. */
  private scheduleBriefRetry(briefId: string, generation: number): void {
    if (this.disconnected || this.generation !== generation) return;
    if (this.briefRetryTimers.has(briefId)) return;
    const attempts = this.briefRefreshRetries.get(briefId) ?? 0;
    this.briefRefreshRetries.set(briefId, attempts + 1);
    const delay = Math.min(this.backoffBaseMs * 2 ** attempts, this.backoffMaxMs);
    const timer = this.schedule(() => {
      if (this.briefRetryTimers.get(briefId) !== timer) return;
      this.briefRetryTimers.delete(briefId);
      this.refreshBriefSoon(briefId);
    }, delay);
    this.briefRetryTimers.set(briefId, timer);
  }

  private setConnection(connection: ConnectionState): void {
    if (this.state.connection === connection) return;
    this.state = { ...this.state, connection };
    this.notify();
  }

  private notify(): void {
    for (const listener of this.listeners) listener();
  }
}

// ---------------------------------------------------------------------------
// Selectors
// ---------------------------------------------------------------------------

/**
 * True when `card` is still waiting for the Commander.
 *
 * This is the console's one statement of what "open" means, and every view asks it through
 * [`selectOpenCards`] rather than re-deciding for itself. The Hub's inbox projection only ever
 * carries `Open` cards (`db::open_attention_cards` binds `status = Open`) and the store deletes an
 * entry on its `attention_card_resolved` / `attention_card_superseded` frame, so a card held here is
 * open in practice as well as in name. The predicate is stated once anyway: a rule three views keep
 * in step by hand is a rule that drifts, and a frame that ever did carry a status must not silently
 * change what the inbox, the fleet binding and the sign-off offer each render.
 */
export function isOpenCard(card: AttentionCard): boolean {
  return card.status === "open";
}

/**
 * The **open** cards only, in the Hub's inbox order: descending `priority_score`, then the card that
 * has waited longest, then the identifier (`attention_ranker::AttentionRanker::rank`).
 *
 * The status filter is part of the selector and not of each view ([`isOpenCard`]): a view that wants
 * one brief's cards, one kind of card or one session's binding filters on top of this; it never
 * re-decides what "open" means.
 */
export function selectOpenCards(state: PanelState): AttentionCard[] {
  return Object.values(state.attentionCardsById)
    .filter(isOpenCard)
    .sort(
      (a, b) =>
        b.priority_score - a.priority_score ||
        a.created_at_ms - b.created_at_ms ||
        a.card_id.localeCompare(b.card_id),
    );
}

/** The live agent sessions — managed worktree sessions and unmanaged terminals — newest first. */
export function selectAgentFleet(state: PanelState): AgentHeartbeatEvent[] {
  return Object.values(state.agentFleetById).sort((a, b) => b.reported_at_ms - a.reported_at_ms);
}

function sessionToHeartbeat(session: AgentSessionResponse): AgentHeartbeatEvent {
  return {
    session_id: session.session_id,
    managed: session.managed,
    agent_kind: session.agent_kind ?? null,
    state: session.state,
    active_tool: session.active_tool,
    tool_started_at_ms: session.tool_started_at_ms ?? null,
    cwd: session.cwd,
    session_label: session.session_label ?? null,
    reported_at_ms: session.reported_at_ms,
  };
}

function keyById<T>(items: readonly T[], key: (item: T) => string): Record<string, T> {
  const out: Record<string, T> = {};
  for (const item of items) out[key(item)] = item;
  return out;
}
