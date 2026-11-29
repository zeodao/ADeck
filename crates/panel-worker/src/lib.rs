//! `panel-worker` — the Work PC daemon.
//!
//! This crate currently delivers the **L2 managed agent driver layer** (`drivers`): the generic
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
//! Everything else the Worker will own (Git worktrees, the `Sanitizer`, the loopback IPC server,
//! the Hub connection) lands in later tickets.
//!
//! ```text
//! drivers::AgentDriver        trait: spawn a managed session from a SpawnConfig
//! drivers::PiDriver           `pi --mode rpc` command line, env, and supervision
//! drivers::ManagedAgentSession trait: prompt, feedback, abort, subscribe to telemetry
//! drivers::AgentTelemetryEvent typed stdout JSONL events broadcast to subscribers
//! ```

#![forbid(unsafe_code)]

pub mod drivers;
