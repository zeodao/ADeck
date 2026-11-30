# ADR 0010 — Two INT-T1 acceptance criteria are verified at a seam their own wording forbids

- Status: accepted
- Date: 2026-11-30
- Amends `docs/specs/master-execution-plan.md` §4 (`INT-T1`, AC3 and the sandbox sentence), and
  records why `tests/e2e/**` verifies those two criteria the way it does
- Decision: **D14** — the DAG invariant is not weakened to make an acceptance criterion literal

## Context

`INT-T1` (ticket 20) is the workspace-wide end-to-end suite. Two of its acceptance criteria cannot be
read literally, and both were discovered while building it:

1. **AC3** asks that "concurrent tickets `T2` and `T3` produce a unit test failure in Phase A **and** a
   Git merge conflict on `panel/<brief_id>/integration` in Phase B", with "zero blocking `AttentionCard`
   items". A Git content conflict requires both branches to modify the same path, i.e. both tickets must
   own it. `TicketDAGDraft::validate()` (`crates/panel-protocol/src/dag.rs`, M1-T2) rejects a frozen
   graph whose *concurrent* tickets have overlapping `owned_paths`, and `POST
   /api/v1/attention-inbox/{card_id}/resolve` refuses to freeze such a draft. The Hub is therefore
   structurally unable to dispatch the graph AC3 describes: through a Hub-frozen diamond, the Phase B
   conflict is unreachable, not merely unexercised.
2. **The sandbox sentence** asks the suite to drive "the `panel-web` state store" inside "the same
   integration test sandbox" as the Hub, MCP, Worker and temporary Git repository. The console's
   contract is the Hub's HTTP/SSE surface, but its state layer is TypeScript, and the Rust scenarios'
   sandbox lives in a `tempfile` directory owned by a Rust process. Joining the two in one process
   boundary would mean either exporting the Hub's frames as a fixture (which is no longer the Hub) or
   re-implementing the Worker in TypeScript inside the Rust test.

## Decision

**D14: the DAG invariant wins.** `TicketDAGDraft::validate()` is not relaxed, and the suite does not
fake a Hub dispatch of a graph the Hub refuses. AC3 is verified in two parts, and both parts assert the
criterion's *intent* — a self-healed verification that never escalates:

- **Phase A, end to end.** The diamond `T1 → (T2, T3) → T4` is frozen through the Hub, both arms fail
  their own `verify_cmds` on the first attempt, both are repaired from the Phase A diagnosis inside the
  same `pi` session, every ticket lands, and the Attention Inbox never holds a blocking card
  (`tests/e2e/tests/scenario3_self_healing.rs`, Part A).
- **Phase B, at the Worker's verifier seam.** Two tickets whose `owned_paths` overlap are handed to
  `VerifyLoop::run_ticket` concurrently: the production `IntegrationMergeLock`, the production conflict
  diagnosis, the production steering prompt, the production union commit and the production retry
  budget, over the same real repository and the same real `pi` child the Hub-driven part uses. Exactly
  one arm meets the conflict, both land, and `repair_attempts ≤ 3`. Two *separate* facts are asserted
  there, because they prove different things: the verifier's event stream carries **no
  `TicketFailed`** — the signal that the repair budget was exhausted — and the Hub's Attention Inbox
  holds **no blocking card**. They are separate because a Stage 3 failure does not open a card at all:
  `WebRuntime::on_ticket_failed` (`crates/panel-hub/src/web_api.rs`) only moves the ticket to `Failed`
  and publishes `ticket_status_changed`, and `AttentionKind` (`crates/panel-protocol/src/domain.rs`)
  has no failure variant. The inbox scan therefore proves that none of the three kinds that can be
  **open while a Stage 3 ticket runs** appeared — `tier2_approval_gate`, `stage3_blocked_question`,
  `degraded_recovery` — and it names the other two rather than implying them: `stage2_spec_gate` was
  resolved before Stage 3 began (the inbox lists open cards only), and `stage4_sign_off` is asserted
  *present* by the same scan, which is what shows the scan is reading a live inbox instead of an empty
  one. The absence of `TicketFailed` is what proves the self-repair actually happened.

The same seam covers master-plan §5 Gate 3's other clause, "L1 `tool_call` **and** Phase A both block
`owned_paths` violations". Part B's third ticket (`C3`) attempts an out-of-bounds `write` that the
shipped `pi-panel-bridge` `tool_call` hook refuses before the file exists — the agent honours the
verdict, which the child's own record shows — and then makes a write the extension cannot see, which
Phase A rejects through `git diff --name-only` and steers a repair for; the repair reverts the file, the
ticket lands, and neither attempt's bytes reach the Hub or the verifier's event stream. Both layers are
the production code; only the dispatch is the harness's, and a Hub-frozen graph is why (`owned_paths`
orthogonality again — the file C3 must not touch is one another ticket owns).

The seam is `VerifyLoop::run_ticket` rather than the Hub because `VerifyLoop` is the component that owns
Phase B: the conflict, the lock, the repair loop and the budget all live there, and the Hub's only role
in Phase B is to have dispatched the ticket. A Hub-side relaxation of the DAG invariant would be a
different decision with its own blast radius (two concurrent tickets writing one path is exactly the
collision `owned_paths` exists to prevent), so it is out of scope for a verification ticket.

**The console leg has its own sandbox, and says so.** `tests/e2e/web` boots its own `panel-hub` process
(`PANEL_HUB_DB` in a temp directory, `PANEL_HUB_BIND=127.0.0.1:0`), drives it from `panel-web`'s real
`PanelClient`/`SseStore` over real HTTP and SSE, and scripts the Worker side in TypeScript. It is a
*console* sandbox: its subject is the Hub's frames and the store's reduction of them, and its brief is
`fast_track = true` so Stage 2.2 has no external proposal to wait for. The blind `solution-mcp` round,
the temporary Git repository, the Worker daemon and the real agent are the Rust scenarios' subject and
stay there. The two legs are joined by the contract, not by a shared process: both drive the same
`panel_hub::router`, and the console leg asserts the Hub's own persisted `AcceptanceBundle` (ADR-0008
§1) rather than a fixture. The boundary runs both ways: the console leg spawns the `panel-hub` binary,
so `pnpm -r test` needs a Rust toolchain (`cargo build -p panel-hub`, with the artifact path taken from
`--message-format=json` so `CARGO_TARGET_DIR` and the profile are honoured), and the Rust scenarios
need Node for the L1 bridge (deviation 6 of `tests/e2e/README.md`). Each leg documents the other
leg's toolchain as its own prerequisite rather than pretending the gate is single-language.

## Consequences

- AC3's letter changes: "concurrent T2/T3 produce … a Git merge conflict" is verified as "concurrent
  tickets with overlapping ownership produce … a Git merge conflict at the verifier seam, and the
  Hub-dispatched diamond never needs to". A future reader must not read the split as a gap in coverage:
  the conflict path is covered by a test that would fail if the lock, the diagnosis, the feedback or the
  budget regressed.
- The zero-blocking-card assertion is made from both sides: the Hub's Attention Inbox in Part A, and the
  same inbox after the verifier seam in Part B. Neither scan can see a Stage 3 *failure*, because the
  Hub opens no card for one — so the absence of `TicketFailed` is asserted separately, and the two
  together are the criterion's evidence. Each scan covers exactly the three `AttentionKind` variants a
  Stage 3 run can leave open (`tier2_approval_gate`, `stage3_blocked_question`, `degraded_recovery`);
  the two stage gates are accounted for by name, `stage2_spec_gate` resolved earlier and
  `stage4_sign_off` asserted open. A future card kind for exhaustion, or a sixth variant, would have
  to be added to both the scan and this ADR.
- The console leg's sandbox boundary is a test-architecture choice with a real cost: the shared
  sandbox's Hub and the console's Hub are two processes, so a Hub-side regression that only appears
  under Worker traffic is caught by the Rust scenarios, not by the console leg. The console leg's value
  is the opposite direction — the store's reduction of real frames — and it keeps the console's
  typecheck/test bar (`pnpm -r typecheck`, `pnpm -r test`) inside the same gate.
- If the DAG invariant is ever relaxed (a different product decision), AC3 can be restored to its
  literal form by freezing an overlapping diamond; nothing else in this ADR would need to change.
