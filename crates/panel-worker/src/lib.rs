//! `panel-worker` — the Work PC daemon that talks to `panel-hub` and drives local agents.
//!
//! The crate is assembled ticket by ticket:
//!
//! * [`sanitizer`] — the three-layer deterministic [`Sanitizer`](sanitizer::Sanitizer) that
//!   rewrites `<REPO_ROOT>`/`<HOME>` paths in place (L2 normalization), blocks credentials and
//!   high-entropy tokens (L1), blocks private network fingerprints (L2 blocking), and blocks
//!   `>15`-line control-flow implementation blocks while letting arbitrarily long public contract
//!   signatures through (L3).
//! * [`baseline_scanner`] — [`BaselineScanner`](baseline_scanner::BaselineScanner) builds a
//!   sanitized `RepoBaselineFacts` for a bound repository.
//! * [`drivers`] — the L2 managed agent driver layer: the generic
//!   [`drivers::AgentDriver`] trait plus the `pi --mode rpc` implementation
//!   [`drivers::PiDriver`]. A managed [`drivers::ManagedAgentSession`] is the single authoritative
//!   lifecycle and telemetry channel for a session `panel-worker` spawned; its `stdin`/`stdout`
//!   JSONL stream is the only lifecycle source for those sessions, so the L1 `pi-panel-bridge`
//!   extension stays silent for them (see `docs/specs/m6-agent-plugins.md` §1 and `GLOSSARY.md`).
//!
//! The read-only-exploration profile is a *process-level* guarantee: `Stage2ReadOnly` spawns `pi`
//! with `--tools read,grep,find,ls`, so `bash`, `edit`, and `write` do not exist inside the child
//! at all rather than being denied by a prompt.
//!
//! Vocabulary follows `GLOSSARY.md` §5: a payload leaving the workstation passes through
//! `Sanitizer::scrub_and_validate`, and repository paths travel as `<REPO_ROOT>/…`.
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

pub mod baseline_scanner;
pub mod drivers;
pub mod sanitizer;

pub use baseline_scanner::{BaselineScanError, BaselineScanner};
pub use sanitizer::{
    Sanitizer, SanitizerConfig, SanitizerError, SanitizerViolation, DEFAULT_MAX_IMPL_LINES,
    HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER,
};
