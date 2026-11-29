# ADR 0002 — The monotonic event `seq_id` lives at the Hub upload boundary, not in the L2 driver

- Status: accepted
- Date: 2026-02-20
- Amends `docs/architecture.md` §1 point 4 (L2 `PiDriver`), which described the `pi --mode rpc` JSONL
  stream as carrying a monotonic `seq_id`.

## Context

Two counters were conflated in the architecture description:

- the L2 stream (`AgentTelemetryEvent` lines on the managed session's `stdout`), consumed in order by
  `panel-worker`; and
- the Hub upload identity, `panel_protocol::wire::WorkerEventEnvelope { seq_id, worker_id,
  emitted_at_ms, event }`, which is what `panel-hub` deduplicates a retried batch by.

Giving the driver a counter of its own would produce one event with two competing sequences: the
driver's, which the Hub never sees, and the envelope's, which is the only one that decides whether a
retry applies twice.

## Decision

Only `WorkerEventEnvelope` carries `seq_id`. `hub_link` assigns it when the event is persisted into
the local SQLite WAL queue (strictly increasing per Worker, never reused), which is also the moment
the event becomes durable. `drivers::AgentTelemetryEvent` stays unsequenced and is consumed in stream
order.

## Consequences

- `(worker_id, seq_id)` is a single, monotonic, locally durable identity: reconcile can report
  `reported_seq_id`, and the Hub's `last_ack_seq_id` is directly comparable with it.
- Telemetry that a consumer misses cannot be re-requested by sequence; it is best-effort by design,
  while every *reported* event (Stage 2/3/4 outcomes, baselines, heartbeats the bridge asks to send)
  goes through the WAL and is replayed.
