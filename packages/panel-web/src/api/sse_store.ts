/**
 * The live console state: one SSE subscription plus the read-through snapshot that heals it.
 *
 * # Why a store and not a query cache
 *
 * `panel-hub` publishes *deltas* (`docs/specs/m5-panel-web.md` §"Centralized SSE Store"): a card was
 * created, a ticket moved to `MergingIntegration`, an agent heartbeat arrived. The console keeps
 * those in normalized maps keyed exactly the way the Hub keys them (`attentionCardsById`,
 * `briefsById`, `ticketsByBriefId`, `fleetById`, …) so an update is a map write and the views re-read
 * one record instead of re-fetching a page.
 *
 * # The one gap deltas cannot close, and how it is closed
 *
 * A browser's `EventSource` can drop a socket at any time, and the Hub drops frames for a subscriber
 * that has gone away rather than stalling a writer (`web_api::event_stream`). So the store re-reads
 * the whole projection on every (re)connect: `GET /api/v1/attention-inbox`, `GET /api/v1/projects`,
 * then the briefs and tickets behind each project. That is the "re-fetches state on reconnect"
 * guarantee — a missed `attention_card_superseded` still removes the card.
 *
 * # Ordering
 *
 * The stream is opened *before* the snapshot is read, and frames that land while the snapshot is in
 * flight are buffered and replayed on top of it. Opening first is what guarantees no frame is lost;
 * replaying after is what guarantees a frame that raced an older snapshot still wins.
 *
 * # Quick Batches
 *
 * `batch_group_id` is a SHA-256 digest the Hub computes per read, and a batch exists only for cards
 * whose decision the Hub can apply in one transaction. The console therefore never invents a group:
 * a card event is applied at once *and* triggers a re-read of `GET /api/v1/attention-inbox`, which is
 * the only place batch membership comes from.
 *
 * # Backoff
 *
 * A dropped stream retries with exponential backoff (`1 s, 2 s, 4 s, …` capped at `30 s`), and a
 * connection that reaches `live` resets the ladder. `setTimeout`/`clearTimeout` and the
 * `EventSource` factory are injected so a test can assert the ladder without waiting for it.
 *
 * @see docs/specs/m5-panel-web.md §"Implementation Decisions §1. Architecture & State Management"
 */
import { ApiError, PanelClient } from "./client";
import {
  applyEvent,
  changesQuickBatches,
  emptyPanelData,
  parseFrame,
  SSE_EVENT_NAMES,
  type PanelData,
} from "./events";
import type { AttentionCard, AttentionResolution } from "../../../../schemas/typescript/panel-protocol";
import type { BriefSummary, QuickBatch, TicketResponse } from "./hub_rest";

/** Where the subscription stands. */
export type ConnectionState = "idle" | "connecting" | "live" | "reconnecting";

/** Everything the views render, as one immutable snapshot. */
export interface PanelState extends PanelData {
  /** Where the subscription stands. */
  connection: ConnectionState;
  /** When the last full snapshot was read, in Unix milliseconds; `null` before the first one. */
  snapshotAtMs: number | null;
}

/** The part of a browser `EventSource` the store uses, so a test can supply its own. */
export interface EventSourceLike {
  addEventListener(name: string, listener: (event: { data: string }) => void): void;
  removeEventListener?(name: string, listener: (event: { data: string }) => void): void;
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
  private attempts = 0;
  private retryTimer: number | null = null;
  private buffering: { name: string; raw: string }[] | null = null;
  private inboxRefresh: Promise<void> | null = null;
  private inboxRefreshQueued = false;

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
    this.state = { ...emptyPanelData(), connection: "idle", snapshotAtMs: null };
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

  /** Open the stream and read the snapshot. Idempotent while a connection is up. */
  connect(): Promise<void> {
    if (this.source !== null) return this.connectPromise ?? Promise.resolve();
    if (this.connectPromise !== null) return this.connectPromise;
    this.connectPromise = this.establish().finally(() => {
      this.connectPromise = null;
    });
    return this.connectPromise;
  }

  private async establish(): Promise<void> {
    this.disconnected = false;
    this.setConnection("connecting");
    this.buffering = [];
    this.openStream();

    try {
      await this.loadSnapshot();
    } catch (error) {
      if (error instanceof ApiError && error.isUnauthenticated) {
        // The session is gone; the client already told the shell. Retrying would just 401 again.
        this.disconnect();
        return;
      }
      this.retry();
      return;
    }
    if (this.disconnected) return;

    const buffered = this.buffering ?? [];
    this.buffering = null;
    for (const frame of buffered) this.apply(frame.name, frame.raw);

    this.attempts = 0;
    this.setConnection("live");
  }

  /** Close the stream, cancel a pending retry and forget the retry ladder. */
  disconnect(): void {
    this.disconnected = true;
    this.closeStream();
    this.buffering = null;
    if (this.retryTimer !== null) {
      this.cancel(this.retryTimer);
      this.retryTimer = null;
    }
    this.attempts = 0;
    this.setConnection("idle");
  }

  /**
   * Resolves once no healing read or replay is in flight.
   *
   * Views never need it; tests do, and so does anything that wants a converged state before asserting.
   */
  async whenIdle(): Promise<void> {
    for (;;) {
      const pending = this.connectPromise ?? this.inboxRefresh;
      if (pending === null) return;
      await pending;
    }
  }

  // -------------------------------------------------------------------------
  // Stream
  // -------------------------------------------------------------------------

  private openStream(): void {
    const source = this.createEventSource(this.client.eventStreamUrl());
    this.source = source;
    for (const name of SSE_EVENT_NAMES) {
      source.addEventListener(name, (event) => this.onFrame(name, event.data));
    }
    source.onerror = () => {
      // A replaced or already-closed stream must not drive the retry loop.
      if (this.source !== source) return;
      this.retry();
    };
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
  }

  private retry(): void {
    if (this.disconnected) return;
    this.closeStream();
    this.buffering = null;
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

  /** Read the whole projection, then replace the state that this projection owns. */
  private async loadSnapshot(): Promise<void> {
    const inbox = await this.client.inbox();
    const projects = await this.client.projects();

    const briefsById: Record<string, BriefSummary> = {};
    const ticketsByBriefId: Record<string, Record<string, TicketResponse>> = {};
    for (const project of projects) {
      const detail = await this.client.project(project.project_id);
      for (const brief of detail.briefs) {
        briefsById[brief.brief_id] = brief;
        const briefDetail = await this.client.brief(brief.brief_id);
        briefsById[brief.brief_id] = briefDetail.brief;
        ticketsByBriefId[brief.brief_id] = keyById(briefDetail.tickets, (ticket) => ticket.ticket_id);
      }
    }

    this.state = {
      ...this.state,
      attentionCardsById: keyById(inbox.cards, (card) => card.card_id),
      quickBatches: inbox.batches,
      projectsById: keyById(projects, (project) => project.project_id),
      briefsById,
      ticketsByBriefId,
      snapshotAtMs: this.clock(),
    };
    this.notify();
  }

  /** Re-read the inbox, the only authority on which cards are open and how they batch. */
  private refreshInboxSoon(): void {
    if (this.inboxRefresh !== null) {
      this.inboxRefreshQueued = true;
      return;
    }
    this.inboxRefresh = this.refreshInbox()
      .catch(() => undefined)
      .finally(() => {
        this.inboxRefresh = null;
        if (this.inboxRefreshQueued) {
          this.inboxRefreshQueued = false;
          this.refreshInboxSoon();
        }
      });
  }

  private async refreshInbox(): Promise<void> {
    const inbox = await this.client.inbox();
    this.state = {
      ...this.state,
      attentionCardsById: keyById(inbox.cards, (card) => card.card_id),
      quickBatches: inbox.batches,
    };
    this.notify();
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
 * The open cards in the Hub's inbox order: descending `priority_score`, then the card that has
 * waited longest, then the identifier (`attention_ranker::AttentionRanker::rank`).
 */
export function selectOpenCards(state: PanelState): AttentionCard[] {
  return Object.values(state.attentionCardsById).sort(
    (a, b) =>
      b.priority_score - a.priority_score ||
      a.created_at_ms - b.created_at_ms ||
      a.card_id.localeCompare(b.card_id),
  );
}

/** One brief's tickets, in the order the DAG froze them. */
export function selectTickets(state: PanelState, briefId: string): TicketResponse[] {
  return Object.values(state.ticketsByBriefId[briefId] ?? {});
}

/** The live agent sessions, newest heartbeat first. */
export function selectFleet(state: PanelState): AgentHeartbeatSnapshot[] {
  return Object.values(state.fleetById).sort((a, b) => b.reported_at_ms - a.reported_at_ms);
}

/** The Quick Batches the Hub grouped, as the inbox shows them. */
export function selectQuickBatches(state: PanelState): QuickBatch[] {
  return state.quickBatches;
}

/** A resolution as the console records it, re-exported for the views that build one. */
export type { AttentionResolution };

/** An agent heartbeat, as the fleet monitor lists it. */
export type AgentHeartbeatSnapshot = PanelData["fleetById"][string];

function keyById<T>(items: readonly T[], key: (item: T) => string): Record<string, T> {
  const out: Record<string, T> = {};
  for (const item of items) out[key(item)] = item;
  return out;
}
