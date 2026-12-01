/**
 * The live console state: one SSE subscription plus the read-through snapshot that heals it.
 *
 * # Why a store and not a query cache
 *
 * `panel-hub` publishes *deltas* (`docs/specs/m5-panel-web.md` §"Centralized SSE Store"): a card was
 * created, a ticket moved to `MergingIntegration`, an agent heartbeat arrived. The console keeps
 * those in the normalized maps that section names — `attentionCardsById`, `projectsById`,
 * `briefsById`, `ticketsByBriefId` and `agentFleetById` — so an update is a map write and the views
 * re-read one record instead of re-fetching a page. `roundsByBriefId` holds the Stage 2 round
 * (`round` number, head commit, `comparison_report`) that the Spec Studio reads.
 *
 * # The one gap deltas cannot close, and how it is closed
 *
 * A browser's `EventSource` can drop a socket at any time, and the Hub drops frames for a subscriber
 * that has gone away rather than stalling a writer (`web_api::event_stream`). So the store re-reads
 * everything the Hub can be asked for on every (re)connect: `GET /api/v1/attention-inbox`,
 * `GET /api/v1/projects`, then the briefs, rounds and tickets behind each project. That is the
 * "re-fetches state on reconnect" guarantee — a missed `attention_card_superseded` still removes the
 * card.
 *
 * `agentFleetById` is the one map this read does **not** rewrite, because there is nothing to read it
 * from: the Hub persists no session list and exposes no fleet route (`crates/panel-hub/src/lib.rs`
 * web island), and `session_ended` is the only frame that removes a fleet row. A `session_ended` that
 * was missed while offline therefore leaves a phantom entry until the page is reloaded. That gap is
 * the Hub's to close (a persisted live-session record plus a `GET` route); it is recorded as
 * `docs/adr/0008-the-console-reads-persisted-stage-3-4-facts.md` §4 rather than papered over here.
 *
 * The snapshot is an N+1 read (one project detail, then one brief detail per brief) and it runs
 * sequentially, deliberately: it only happens on (re)connect, and a deterministic request order is
 * what lets an operator read a Hub access log and see exactly which read failed.
 *
 * # Ordering
 *
 * The stream is opened *before* the snapshot is read, and frames that land while the snapshot is in
 * flight are buffered and replayed on top of it. Opening first is what guarantees no frame is lost;
 * replaying after is what guarantees a frame that raced an older snapshot still wins.
 *
 * # Quick Batches
 *
 * Quick Batch membership is the Hub's answer, not the console's guess. A group id is
 * `sha256(project_id + kind + ordered option ids)` — reproducible from the card — but membership
 * also requires that *every* option of the card is one the Hub may apply as a plain decision reply
 * (`web_api::is_batchable`, which owns the rule for which options advance a state machine). The
 * console therefore applies a card frame at once and then re-reads `GET /api/v1/attention-inbox`
 * rather than mirroring the router's ownership table and drifting from it; that read is one extra
 * round trip per card frame, and if it fails the state says so (`quickBatchesStale`) instead of
 * showing batches that may no longer exist.
 *
 * # Backoff
 *
 * A dropped stream retries with exponential backoff (`1 s, 2 s, 4 s, …` capped at `30 s`), and a
 * connection that reaches `live` resets the ladder. `setTimeout`/`clearTimeout` and the
 * `EventSource` factory are injected so a test can assert the ladder without waiting for it.
 *
 * @see docs/specs/m5-panel-web.md §"Implementation Decisions §1. Architecture & State Management"
 */
import {
  ApiError,
  PanelClient,
  type AgentHeartbeatEvent,
  type AttentionCard,
} from "./client";
import {
  applyEvent,
  changesQuickBatches,
  emptyPanelData,
  parseFrame,
  SSE_EVENT_NAMES,
  type PanelData,
} from "./events";
import type { BriefSummary, TicketResponse } from "./hub_rest";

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

  /**
   * Read every projection the Hub can serve, then replace the state that read owns.
   *
   * Cards, projects, briefs, rounds and tickets are all rewritten; `agentFleetById` is left alone
   * because no route answers it (see this module's header and ADR 0008 §4).
   */
  private async loadSnapshot(): Promise<void> {
    const inbox = await this.client.inbox();
    const projects = await this.client.projects();

    const briefsById: Record<string, BriefSummary> = {};
    const roundsByBriefId: PanelState["roundsByBriefId"] = {};
    const ticketsByBriefId: Record<string, Record<string, TicketResponse>> = {};
    for (const project of projects) {
      const detail = await this.client.project(project.project_id);
      for (const brief of detail.briefs) {
        briefsById[brief.brief_id] = brief;
        const briefDetail = await this.client.brief(brief.brief_id);
        briefsById[brief.brief_id] = briefDetail.brief;
        if (briefDetail.round !== null) roundsByBriefId[brief.brief_id] = briefDetail.round;
        ticketsByBriefId[brief.brief_id] = keyById(briefDetail.tickets, (ticket) => ticket.ticket_id);
      }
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
    this.inboxRefresh = this.refreshInbox().finally(() => {
      this.inboxRefresh = null;
      if (this.inboxRefreshQueued) {
        this.inboxRefreshQueued = false;
        this.refreshInboxSoon();
      }
    });
  }

  private async refreshInbox(): Promise<void> {
    try {
      const inbox = await this.client.inbox();
      this.state = {
        ...this.state,
        attentionCardsById: keyById(inbox.cards, (card) => card.card_id),
        quickBatches: inbox.batches,
        quickBatchesStale: false,
      };
    } catch {
      // The card itself is already applied; only the grouping is unconfirmed, and the state says so.
      // A `401` has already reached the shell through `onUnauthorized`, and the next reconnect
      // re-reads everything.
      if (this.state.quickBatchesStale) return;
      this.state = { ...this.state, quickBatchesStale: true };
    }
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

function keyById<T>(items: readonly T[], key: (item: T) => string): Record<string, T> {
  const out: Record<string, T> = {};
  for (const item of items) out[key(item)] = item;
  return out;
}
