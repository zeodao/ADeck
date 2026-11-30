# `tests/e2e` — the workspace-wide end-to-end suite

One temporary multi-module Git repository, one Hub (SQLite WAL, served over TLS with a throwaway CA),
one `solution-mcp` (with a controlled runner), one Worker (`panel_worker::Daemon`, the crate's own
composition root) driving a real `pi --mode rpc` child over `127.0.0.1` IPC, and the console's state
store driven against a real Hub process.

```text
src/support/repo.rs        a real temporary repository: three Rust modules, a `scripts/check.sh`
                           verification command, worktrees/merges/conflicts
src/support/certs.rs       a throwaway CA + `localhost` leaf, so the Worker↔Hub hop is real TLS
src/support/gate.rs        a severable TCP forwarder: the network switch scenario 4 throws
src/support/hub.rs         `panel_hub::router` served over TLS, with a tap on the Worker island
src/support/mcp.rs         `solution_mcp::McpServer` over HTTP, controlled runner + tap
src/support/worker.rs      `panel_worker::Daemon` (its WAL, IPC, worktrees, PiDriver, runners)
src/support/pi_script.rs   the script the `scripted-pi` child executes, and the records it leaves
src/support/fixtures.rs    the Stage 1/2 payloads: brief, facts, proposals, diamond DAG, report
src/support/stack.rs       the booted platform the scenarios drive
src/bin/scripted_pi.rs     a deterministic `pi --mode rpc`: real JSONL on stdin/stdout, real Git work,
                           and Stage 2 submitted through the L1 bridge (see below)
tests/scenario1_…          the four-stage closed loop, dual proposal and diamond DAG
tests/scenario2_…          the in-turn sanitizer/validator self-repair redline
tests/scenario3_…          Phase A and Phase B self-healing with no human decision
tests/scenario4_…          network disconnect, offline WAL buffering, reconcile replay
web/                       the suite's TypeScript half: `panel-web`'s SSE store against a real
                           `panel-hub`, plus `web/bridge/submit_stage2.ts`, which loads
                           `packages/pi-panel-bridge` and runs one of its Stage 2 tools
```

**What is replaced, and what is not.** Replaced: the model inside the agent. Everything else on the
production path is the shipped code — the Hub is `panel_hub::router` over SQLite WAL, the MCP server is
`solution_mcp::McpServer` over its job manager, the Worker is `panel_worker::Daemon` spawning a real
child, Stage 2 submissions go through the real L1 extension `packages/pi-panel-bridge`, and the
repository is real Git. The scripted child stands in for `pi`'s *model*, not for `pi`'s extension host:
it runs the bridge as a Node process (`web/bridge/submit_stage2.ts`), which loads the extension factory with
the session's own `PANEL_*` environment and executes the tool the profile registered.

## Harness choices that are not the production code path

Each is deliberate, and each is a consequence of a defect recorded under *Findings* or of a decision
recorded in `docs/adr/`. They are confined to `src/support/**` (plus `bridge/`); no scenario and no
product behaviour is weakened by them.

1. **The Worker loop is driven here, not by `Daemon::run`.** The Hub re-delivers every unacknowledged
   directive until the Worker's `ack_cmd_ids` arrives, and `HubLink::flush` only uploads acks on a
   batch that also carries an event — so a `DispatchExplore` stays owed for the whole round. The flush
   loop therefore only runs inside a live `Active` session (which is how `HubLink::run` is structured
   anyway: `Connecting` → reconcile → drain), and directives whose `cmd_id` was already executed are
   not executed twice. `DispatchTicket` gets the same protection from the daemon's own
   `SessionRegistry`; Stage 2 has none (Finding 1).
2. **The project id is adopted as a plain identifier.** The Hub mints `project_<16 hex>`, and the
   Worker's L1 `high_entropy_token` rule classifies that shape as a credential, so a real baseline
   upload of a real project id is refused. The harness renames the freshly created row (no dependent
   rows exist yet) so the rest of the workflow is exercised; see Finding 2.
3. **The diamond's expected-ticket set is recorded up front.** `GLOSSARY.md` §"Expected Ticket Set"
   defines the set as *dispatch-written* and names this harness as its one other writer; the record is
   the same one (`<worktrees>/<project>/<brief>/expected/<ticket_id>`), written out of band because the
   Worker's Stage 4 offer fires as soon as every ticket *it has been told to expect* has landed and the
   "already offered" marker then suppresses later offers — after the root ticket of a diamond that is
   premature. Recorded in `docs/adr/0007-…` (Addendum) rather than only here; see also Finding 3.
4. **Scenario 3 Part B drives `VerifyLoop::run_ticket` directly.** Two concurrent tickets whose
   `owned_paths` overlap is exactly what `TicketDAGDraft::validate()` forbids a Hub from freezing, so a
   Phase B merge conflict between two concurrent tickets is unreachable through a Hub-frozen graph. The
   verifier, the merge lock, the conflict diagnosis, the steering prompt and the retry budget are the
   production ones, over the same repository and the same scripted `pi`. Decision:
   `docs/adr/0010-…` (D14).
5. **The console leg has its own sandbox.** `tests/e2e/web` boots its own `panel-hub` process and
   scripts the Worker side in TypeScript, with a `fast_track` brief. Its subject is the store's
   reduction of the Hub's real frames; the blind `solution-mcp` round, the Git repository and the real
   agent are the Rust scenarios' subject. Recorded in `docs/adr/0010-…` §"The console leg has its own
   sandbox". Consequence, the mirror image of deviation 6: this leg shells out to
   `cargo build -p panel-hub` (reading the artifact path from `--message-format=json`, so
   `CARGO_TARGET_DIR` and the profile are honoured), which means `pnpm -r test` needs a Rust toolchain
   as well as Node.
6. **Stage 2 is submitted by a Node process running the L1 bridge**, not by the scripted child posting
   the IPC envelope itself. The child spawns `node web/bridge/submit_stage2.ts`, which mirrors one `pi`
   tool call: load `packages/pi-panel-bridge`, take the tool the profile registered, execute it against
   the Worker's loopback IPC server, print the tool result. The `422` → `isError: true` mapping, the
   violation flattening and the message text in scenario 2 are therefore the extension's. What is not
   exercised is `pi`'s own extension loader and its model loop; the bridge's package suite covers the
   loader shim. Consequence: the Rust scenarios need the workspace's Node toolchain (`pnpm install`),
   and fail loudly if `node` or `packages/pi-panel-bridge`'s dependencies are missing.

## Findings

Defects observed while building the suite. None is fixed here, because the code that owns each is
outside this ticket's `owned_paths` — `tests/e2e/**`, `Cargo.toml`, `Cargo.lock`, `pnpm-workspace.yaml`,
`package.json`, `pnpm-lock.yaml`. The two record files this suite *adds*
(`docs/adr/0010-…`, and the addendum on `docs/adr/0007-…`) are deliberately outside that set as well:
they are decision records, sanctioned in substance by D14 and by review round 1, not test code, and the
ticket's `owned_paths` were not widened to claim them. The plan's concurrency guarantee rests on
`owned_paths` orthogonality, so an ADR added under this ticket is a coordination cost the orchestrator
accepted rather than something the ticket silently absorbed.

1. **Stage 2 directives are re-delivered for the whole round.** `worker_gateway::deliver_pending` hands
   out every unacked outbox row on every poll, and `HubLink::flush` returns early when the WAL holds no
   events, so an ack cannot travel on its own. A `DispatchExplore`/`DispatchCompare` is therefore
   re-delivered every poll until the round completes, and `Daemon::execute` spawns a *second*
   `ExploreCompareRunner` on the same deterministic snapshot path (`stage2-ro-r<n>`), which fails with
   `fatal: cannot remove a locked working tree`. `DispatchTicket` is guarded by `SessionRegistry`;
   Stage 2 is not.
2. **The Hub's project identifiers trip the Worker's L1 secret rule.** `project_<16 hex>`
   (`db::insert_project`) matches `high_entropy_token`, so `BaselineScanner::scan` refuses its own
   facts and `Daemon::run` logs "the startup baseline scan failed: sanitizer rejected the payload with
   1 violation(s)" — Stage 1 cannot report a baseline for any project the Hub creates.
3. **A diamond's Stage 4 offer is premature and its stale bundle is the one signed off.** Recorded as an
   Addendum to `docs/adr/0007-stage-4-is-triggered-by-the-worker.md`, which is where that mechanism is
   decided; the short version is that the "already offered" marker is armed on an offer that names an
   incomplete requirement, the Hub refuses it, and the refused event is replayed — with its old head and
   `ticket_reports` — once the last ticket lands.
4. **The freeze route publishes no `attention_card_resolved` frame.** `resolve_card` builds the resolved
   frame only for the Stage 2-decision, decision-reply and finalize routes; `FreezeSpec` returns the
   stage and ticket frames, so the console never learns the spec gate closed until it re-reads. (The
   console leg asserts the store's documented healing path — the reconnect snapshot — instead, and says
   so in place.)
