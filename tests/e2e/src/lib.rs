//! End-to-end harness for the Panel platform.
//!
//! The ticket this crate belongs to is one integration suite, not a library, so everything here is
//! `#[doc(hidden)]`-style scaffolding in service of `tests/*.rs`:
//!
//! ```text
//! support::repo    a real temporary multi-module Git repository (worktrees, merges, conflicts)
//! support::certs   a throwaway CA + localhost leaf, so the Worker↔Hub hop is real TLS
//! support::gate    a severable TCP forwarder: the offline-buffering scenario's network switch
//! support::hub     panel_hub::router served over TLS, with a tap on the Worker island
//! support::tap     the wire taps: every request, and the Hub's answers on the two directive routes
//! support::mcp     solution_mcp::McpServer over HTTP with a controlled runner and a tap
//! support::worker  panel_worker::Daemon (the crate's composition root) running for real
//! support::pi_script   the script the `scripted-pi` child executes, and what it records
//! support::fixtures    the Stage 1/2 payloads (brief, facts, proposals, diamond DAG, report)
//! support::stack   the booted platform the four scenarios drive
//! ```
//!
//! Nothing the ticket names as a seam is stubbed: the Hub is the production router over SQLite WAL,
//! `solution-mcp` is the production JSON-RPC surface over the production job manager, the Worker is
//! the production daemon with the production `PiDriver` spawning a real child process, and the
//! repository is real Git. The only replacement is the model inside the agent — that child is
//! [`scripted-pi`](../src/bin/scripted_pi.rs), and the `panel-web` console state store is driven from
//! `tests/e2e/web` against the same Hub.

pub mod support;
