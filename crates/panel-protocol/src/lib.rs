//! `panel-protocol` — the single source of truth for the panel control plane contract.
//!
//! This crate is deliberately **zero-I/O**: it contains pure data structures, deterministic
//! state-machine guards, and JSON Schema derive support. It must never depend on an async
//! runtime, a network stack, a database driver, or perform file I/O.
//!
//! See `GLOSSARY.md` for the canonical domain vocabulary used throughout.

#![forbid(unsafe_code)]

pub mod dag;
pub mod domain;
pub mod state;
pub mod validation;

pub use dag::*;
pub use domain::*;
pub use state::*;
pub use validation::*;
