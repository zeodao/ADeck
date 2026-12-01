# ADR 0001 — An ingested Worker event is applied through a durable ledger, not inside the ingest transaction

- Status: accepted
- Date: 2026-02-20
- Supersedes the literal reading of `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule
  Boundaries" → `worker_gateway` → `events` ("Processes `WorkerEventBatch` inside a single SQLite
  transaction … applies state machine transitions … updates `worker.last_ack_seq_id`").

## Context

The Worker uploads a `WorkerEventBatch` and the Hub answers with `EventsAccepted`. The response
carries a new `last_ack_seq_id`, and the Worker retires everything up to it from its local WAL queue.
That makes the ack a promise: from the moment the Hub answers, the event will never be sent again.

What the Hub owes *after* the ack is the state-machine effect: `TicketSucceeded` → unlock the DAG,
`Stage2CompareCompleted` → open the `Stage2SpecGate` card, `AcceptanceBundleReady` → advance to
`Accept`. If the ack commits but the effect does not, nothing can recover it: the retry is filtered
out by `seq_id <= last_ack_seq_id`, and reconcile only re-queues outbound commands. This was the
worst finding of the R1 review (both axes found it independently).

The spec's wording — one transaction for ack *and* transitions — cannot be implemented literally.
`WebRuntime::apply_event` is not pure SQL: a Stage 2.1 completion calls `BlindMcpClient` over HTTP
(bounded by `McpCallPolicy`) and hands the minutes-long polling to a background driver, and every
applied event publishes SSE frames. Holding SQLite's single write lock across a remote HTTP call
would stall the whole Hub — the long poll, the outbox, every other Worker.

## Decision

Ingestion and application are two steps joined by a durable ledger:

1. `Db::ingest_event_batch` commits, in one transaction: the `ack_cmd_ids`, one
   `worker_event_log` row per newly applied event (payload, kind, `emitted_at_ms`), and the new
   `workers.last_ack_seq_id`. An acknowledged event is therefore always *readable back*.
2. `WebRuntime::apply_pending` reads the ledger rows with `applied_at_ms IS NULL`, applies each one
   through `WebRuntime::apply_event` in `(worker_id, seq_id)` order, and closes the row only after
   the effect committed. A failed application keeps its row.

`apply_pending` is called after every batch, on `POST /api/v1/worker/reconcile` (before the directive
is computed, so `replayed_seq_ids` reports what is still owed), and once at Hub boot.

The invariant is at-least-once **application** on top of exactly-once **delivery**: every stage step
is already a compare-and-set (`claim_stage2_explore`, `transition_ticket`, `mark_tickets_ready`), so
re-applying an event whose first attempt partially landed is refused rather than duplicated.

## Consequences

- An acked event can never be unapplied: the ack and the replay source commit together.
- The Hub now owns a tenth table (`worker_event_log`) beyond the spec's nine. `CORE_TABLES` keeps the
  spec's list; the ledger is documented where it is created.
- The reconcile directive grew `last_ack_seq_id` and `replayed_seq_ids`, so the "acked but not yet
  applied" position is observable from the wire instead of only from a log line.
- A Hub that boots without `PANEL_HUB_SOLUTION_MCP_*` no longer loses a Stage 2.1 event: the effect
  fails, the row stays, and the next batch, reconcile or boot replays it.
- The ledger is not compacted yet. Rows are small and the sequence is per Worker; a retention job is
  a follow-up, not a correctness requirement.
