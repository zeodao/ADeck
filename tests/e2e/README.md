# `tests/e2e` — the workspace-wide end-to-end suite

One temporary multi-module Git repository, one Hub (SQLite WAL, served over TLS with a throwaway CA),
one `panel-mcp` (`solution-mcp` with a controlled runner), one Worker (`panel_worker::Daemon`, the
crate's own composition root) driving a real `pi --mode rpc` child over `127.0.0.1` IPC, and the
console's state store driven against a real Hub process.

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
src/bin/scripted_pi.rs     a deterministic `pi --mode rpc`: real JSONL on stdin/stdout, real IPC
                           submissions, real Git work in the worktrees
tests/scenario1_…          the four-stage closed loop, dual proposal and diamond DAG
tests/scenario2_…          the in-turn sanitizer/validator self-repair redline
tests/scenario3_…          Phase A and Phase B self-healing with no human decision
tests/scenario4_…          network disconnect, offline WAL buffering, reconcile replay
web/                       the console leg: `panel-web`'s SSE store against a real `panel-hub`
```

Only the model inside the agent is replaced. The Hub is the production router over SQLite WAL, the
MCP server is the production JSON-RPC surface over the production job manager, the Worker is the
production daemon spawning a real child, and the repository is real Git.

## Harness choices that are not the production code path

Each of these is deliberate, and each is a consequence of a defect found while building the suite
(see *Findings*). They are confined to `src/support/**`; nothing in the scenarios or the product is
weakened by them.

1. **The Worker loop is driven here, not by `Daemon::run`.** The Hub re-delivers every unacknowledged
   directive until the Worker's `ack_cmd_ids` arrives, and `HubLink::flush` only uploads acks on a
   batch that also carries an event — so a `DispatchExplore` stays owed for the whole round. The
   flush loop therefore only runs inside a live `Active` session (which is how `HubLink::run` is
   structured anyway: `Connecting` → reconcile → drain), and directives whose `cmd_id` was already
   executed are not executed twice. `DispatchTicket` gets the same protection from the daemon's own
   `SessionRegistry`; Stage 2 has none.
2. **The project id is adopted as a plain identifier.** The Hub mints `project_<16 hex>`, and the
   Worker's L1 `high_entropy_token` rule classifies that shape as a credential, so a real baseline
   upload of a real project id is refused. The harness renames the freshly created row (no dependent
   rows exist yet) so the rest of the workflow is exercised; see Findings 2.
3. **The diamond's expected-ticket set is recorded up front.** The Worker's Stage 4 offer fires as
   soon as every ticket *it has been told to expect* has landed, and the durable "already offered"
   marker then suppresses later offers — after the root ticket of a diamond that is premature. See
   Findings 3.
4. **Scenario 3 Part B drives `VerifyLoop::run_ticket` directly.** Two concurrent tickets whose
   `owned_paths` overlap is exactly what `TicketDAGDraft::validate()` forbids a Hub from freezing, so
   a real Phase B merge conflict between two concurrent tickets is unreachable through a Hub-frozen
   graph. The verifier, the merge lock, the conflict diagnosis, the steering prompt and the retry
   budget are the production ones, over the same repository and the same scripted `pi`.
5. **The console leg uses a fast-track brief.** A Stage 2 event only applies with the Stage 2 engine
   attached, and the standard dual-proposal path (including the blind `solution-mcp` call and its
   zero-`WorkerProposal` redline) is the Rust suite's. The console's frames are identical either way.

## Findings

Defects observed while building the suite; none is fixed here, because the code that owns each is
outside this ticket's `owned_paths` (`tests/e2e/**`, the two lockfiles, `Cargo.toml`,
`pnpm-workspace.yaml`, `package.json`).

1. **Stage 2 directives are re-delivered for the whole round.** `worker_gateway::deliver_pending`
   hands out every unacked outbox row on every poll, and `HubLink::flush` returns early when the WAL
   holds no events, so an ack cannot travel on its own. A `DispatchExplore`/`DispatchCompare` is
   therefore re-delivered every poll until the round completes, and `Daemon::execute` spawns a *second*
   `ExploreCompareRunner` on the same deterministic snapshot path (`stage2-ro-r<n>`), which fails with
   `fatal: cannot remove a locked working tree`. `DispatchTicket` is guarded by `SessionRegistry`;
   Stage 2 is not.
2. **The Hub's project identifiers trip the Worker's L1 secret rule.** `project_<16 hex>`
   (`db::insert_project`) matches `high_entropy_token`, so `BaselineScanner::scan` refuses its own
   facts and `Daemon::run` logs "the startup baseline scan failed: sanitizer rejected the payload with
   1 violation(s)" — Stage 1 cannot report a baseline for any project the Hub creates.
3. **A diamond's Stage 4 offer is premature and its stale bundle is the one signed off.** The daemon
   offers the acceptance bundle when every *dispatched* ticket has landed; after the root of a diamond
   that is one ticket, so the bundle names an incomplete requirement. The Hub refuses it, but the
   refused event keeps its applied-event ledger row and is replayed — with its old head and its old
   `ticket_reports` — as soon as the last ticket lands, so `GET /briefs/{id}/acceptance-bundle` returns
   a bundle for an earlier commit, and `FinalizeAcceptance` names a head that is no longer the
   integration head.
4. **The freeze route publishes no `attention_card_resolved` frame.** `resolve_card` builds the
   resolved frame only for the Stage 2-decision, decision-reply and finalize routes; `FreezeSpec`
   returns the stage and ticket frames, so the console never learns the spec gate closed until it
   re-reads. (The console leg asserts the store's documented healing path — the reconnect snapshot —
   instead, and says so in place.)
