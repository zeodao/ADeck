# `tests/e2e` — the workspace-wide end-to-end suite

One or more temporary multi-module Git repositories, one Hub (SQLite WAL, served over TLS with a
throwaway CA), one `solution-mcp` (with a controlled runner or stub `agy` CLI), one Worker
(`panel_worker::Daemon::run`, the crate's own production loop) driving a real `pi --mode rpc` child
over `127.0.0.1` IPC, and the console's state store driven against a real Hub process.

```text
src/support/repo.rs        a real temporary repository: three Rust modules, a `scripts/check.sh`
                           verification command, worktrees/merges/conflicts
src/support/certs.rs       a throwaway CA + `localhost` leaf, so the Worker↔Hub hop is real TLS
src/support/gate.rs        a severable TCP forwarder: the network switch scenario 4 throws
src/support/hub.rs         `panel_hub::router` served over TLS, with a tap on the Worker island
src/support/tap.rs         the wire taps: what crossed each boundary, requests and the poll answers
src/support/mcp.rs         `solution_mcp::McpServer` over HTTP, controlled runner + tap
src/support/worker.rs      `panel_worker::Daemon::run` (its WAL, IPC, worktrees, PiDriver, runners)
src/support/pi_script.rs   the script the `scripted-pi` child executes, and the records it leaves
src/support/fixtures.rs    the Stage 1/2 payloads: brief, facts, proposals, diamond DAG, report
src/support/stack.rs       the booted platform the scenarios drive
src/bin/scripted_pi.rs     a deterministic `pi --mode rpc`: real JSONL on stdin/stdout, real Git work,
                           and Stage 2 / Tier 2 calls routed through the L1 bridge (see below)
tests/scenario1_…          the four-stage closed loop, dual proposal and diamond DAG
tests/scenario2_…          the in-turn sanitizer/validator self-repair redline
tests/scenario3_…          Phase A and Phase B self-healing with no human decision
tests/scenario4_…          network disconnect, offline WAL buffering, reconcile replay
tests/scenario5_…          pure Rust `AgyCliBackend` (`agy --print` stub, empty cwd, 1x retry)
tests/scenario6_…          same-origin `PANEL_HUB_WEB_DIST` static serving & traversal rejection
tests/scenario7_…          multi-project `worker.toml` auto-sync, concurrent briefs, Stage 2
                           degradation, and Stage 4 conflict recovery via `Accept & Tag`
tests/scenario8_…          in-place blocking Tier 2 approval and live `InjectFeedback` steering
web/                       the suite's TypeScript half: `panel-web`'s SSE store against a real
                           `panel-hub` in one uninterrupted SSE session, plus `web/bridge/`, which
                           loads `packages/pi-panel-bridge` and runs one Stage 2 tool
                           (`submit_stage2.ts`) or one `tool_call` hook (`tool_call_gate.ts`)
```

**What is replaced, and what is not.** Replaced: the model inside the agent (`scripted-pi` in
scenarios 1–4, 7–8, and the deterministic `agy` executable stub in scenario 5). Everything else on
the production path is the shipped code — the Hub is `panel_hub::router` over SQLite WAL, the MCP
server is `solution_mcp::McpServer` over its job manager, the Worker is `panel_worker::Daemon::run`
spawning a real child, Stage 2 submissions and Tier 2/ownership checks go through the real L1
extension `packages/pi-panel-bridge`, and the repository is real Git. The scripted child stands in
for `pi`'s *model*, not for `pi`'s extension host: it runs the bridge as a Node process
(`web/bridge/submit_stage2.ts` and `web/bridge/tool_call_gate.ts`), which loads the extension
factory with the session's own `PANEL_*` environment and executes the tool or `tool_call` hook the
profile registered — whose verdict the child honours the way `pi` does.

## Remaining harness scope & deliberate choices

All four defects previously recorded as Findings 1–4 (Stage 2 directive re-delivery, `project_<16 hex>`
L1 false positive, premature diamond Stage 4 offer, and missing `attention_card_resolved` on
`FreezeSpec`) have been resolved in the product crates and their workarounds removed from `tests/e2e`.
The remaining harness choices are deliberate scope boundaries:

1. **Scenario 3 Part B drives `VerifyLoop::run_ticket` directly.** Two concurrent tickets whose
   `owned_paths` overlap is exactly what `TicketDAGDraft::validate()` forbids a Hub from freezing, so a
   Phase B merge conflict between two concurrent tickets is unreachable through a Hub-frozen graph. The
   verifier, the merge lock, the conflict diagnosis, the steering prompt and the retry budget are the
   production ones, over the same repository and the same scripted `pi`. Decision:
   `docs/adr/0010-…` (D14).
2. **The console leg has its own sandbox.** `tests/e2e/web` boots its own `panel-hub` process and
   scripts the Worker side in TypeScript, with a `fast_track` brief, asserting Stage 1–4 live
   updates in one uninterrupted SSE session. It shells out to `cargo build -p panel-hub` (honouring
   `CARGO_TARGET_DIR`), so `pnpm -r test` requires a Rust toolchain as well as Node.
3. **The L1 bridge is run by a Node process, not by `pi`.** `web/bridge/submit_stage2.ts` and
   `web/bridge/tool_call_gate.ts` load `packages/pi-panel-bridge` via `web/bridge/host.ts` with the
   session's `PANEL_*` environment. What is not exercised is `pi`'s own extension loader and model
   loop; `packages/pi-panel-bridge`'s own unit suite covers the loader shim.
4. **Scenario 4 reads the Hub's applied-event ledger from its SQLite file.** "Each `(worker_id,
   seq_id)` was ingested once" is a statement about `worker_event_log`, which has no HTTP route, so
   Scenario 4 inspects `worker_event_log` directly after replay.
