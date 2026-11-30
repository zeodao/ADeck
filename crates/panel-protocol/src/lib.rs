//! `panel-protocol` — the single source of truth for the panel control plane contract.
//!
//! This crate is deliberately **zero-I/O**: it contains pure data structures, deterministic
//! state-machine guards, and JSON Schema derive support. It must never depend on an async
//! runtime, a network stack, a database driver, or perform file I/O.
//!
//! Modules:
//!
//! * [`card_options`] — the canonical `AttentionCard` option ids, exported as TypeScript constants.
//! * [`state`] — the workflow state machines and their transition guards.
//! * [`domain`] — the Stage 1-4 payloads every module compiles against.
//! * [`dag`] / [`validation`] — the `TicketDAGDraft` and `ComparisonReport` invariants.
//! * [`wire`] — Hub ↔ Worker envelopes, reconcile frames, and the `solution-mcp` tool schemas.
//! * [`ipc`] — the Worker's loopback IPC contracts, including the structured `422` body.
//!
//! The only file I/O in this crate lives in the standalone `export_schemas` binary, which renders
//! the committed `schemas/json/*.schema.json` and `schemas/typescript/panel-protocol.d.ts`
//! artifacts that `panel-web` and `pi-panel-bridge` compile against:
//!
//! ```text
//! cargo run -p panel-protocol --bin export_schemas -- --write   # regenerate
//! cargo run -p panel-protocol --bin export_schemas -- --check   # CI drift gate
//! ```
//!
//! See `GLOSSARY.md` for the canonical domain vocabulary used throughout.

#![forbid(unsafe_code)]

pub mod card_options;
pub mod dag;
pub mod domain;
pub mod ipc;
pub mod state;
pub mod validation;
pub mod wire;

pub use card_options::*;
pub use dag::*;
pub use domain::*;
pub use ipc::*;
pub use state::*;
pub use validation::*;
pub use wire::*;
