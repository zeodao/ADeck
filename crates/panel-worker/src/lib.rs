//! `panel-worker` — the Work PC daemon.
//!
//! The **L2 managed agent driver layer** lives in [`drivers`]: the generic
//! [`drivers::AgentDriver`] trait plus the `pi --mode rpc` implementation
//! [`drivers::PiDriver`]. A managed [`drivers::ManagedAgentSession`] is the single authoritative
//! lifecycle and telemetry channel for a session `panel-worker` spawned; its `stdin`/`stdout`
//! JSONL stream is the only lifecycle source for those sessions, so the L1 `pi-panel-bridge`
//! extension stays silent for them (see `docs/specs/m6-agent-plugins.md` §1 and `GLOSSARY.md`).
//!
//! The read-only-exploration profile is a *process-level* guarantee: `Stage2ReadOnly` spawns `pi`
//! with `--tools read,grep,find,ls`, so `bash`, `edit`, and `write` do not exist inside the child
//! at all rather than being denied by a prompt.
//!
//! # Where the sequence number lives
//!
//! `docs/architecture.md` describes the L2 stream as carrying a monotonic `seq_id`. This crate's
//! driver does not assign one: `panel-protocol`'s `WorkerEventEnvelope` owns `seq_id` (with
//! `worker_id` and `emitted_at_ms`) at the Hub-upload boundary, which is the layer that
//! deduplicates a retried batch. Adding a second counter here would give one event two competing
//! sequences, so [`drivers::AgentTelemetryEvent`] stays unsequenced and is consumed in stream
//! order.
//!
//! ```text
//! drivers::AgentDriver        trait: spawn a managed session from a SpawnConfig
//! drivers::PiDriver           `pi --mode rpc` command line, env, and supervision
//! drivers::ManagedAgentSession trait: prompt, feedback, abort, subscribe to telemetry
//! drivers::AgentTelemetryEvent typed stdout JSONL events broadcast to subscribers
//! ```

#![forbid(unsafe_code)]

pub mod drivers;
