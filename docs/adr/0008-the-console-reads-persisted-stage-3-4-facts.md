# ADR 0008 — The console reads what the Hub persists; three facts it still cannot read

- Status: accepted
- Date: 2026-07-15
- Amends `docs/specs/m5-panel-web.md` (§Implementation Decisions §1 frame list, §2 unmanaged tag,
  §Solution §3 item 3, §4 item 2 and §5 item 2, §Testing Decisions §2 Stage 3/4 good test)

## Context

The M5 console is finished, and three of its four Stage 3/4 facts turned out to have no channel at
all. Two of them are now wired; the third cannot be, and the M5 spec as written claims otherwise. An
operator reading the spec would implement an impossibility, and a reviewer reading the console would
find a view that renders a banner nothing produces.

The four facts the board and the monitor need, and where each one actually comes from:

1. **Ticket state, DAG and the sign-off card** — live `panel-hub` SSE frames
   (`ticket_status_changed`, `attention_card_created`). Wired before this ADR.
2. **The `AcceptanceBundle`** — persisted by the Hub in `briefs.acceptance_bundle_json` when
   `WorkerEvent::AcceptanceBundleReady` opens the `Stage4SignOff` card. `HubEvent` publishes no frame
   for it, so the console reads it over REST.
3. **`retry_count`** — a real column (`tickets.retry_count`, exposed on
   `panel_hub::web_api::TicketResponse`).
4. **The WSL `/mnt/*` warning** — `panel-worker::worktree_mgr::WslMountWarning`, a Worker-local struct
   with no `WorkerEvent` variant. The daemon writes it as a JSON log line and nothing else.

## Decision

1. **The bundle is a REST read, not a frame.** `GET /api/v1/briefs/{brief_id}/acceptance-bundle`
   returns the persisted bundle (`panel_hub::web_api::acceptance_bundle_route`), `null` for a brief
   that has none and `404` for an unknown brief. The shell reads it once for the requirement on screen
   when — and only when — that requirement has an open sign-off card. A frame would have been a second
   copy of a fact the Hub already persisted, and it would still be lost by a console that was not
   connected when it was published; the REST read also serves the reload case exactly.

2. **`retry_count` is rendered from the Hub's row, never invented.** The board prints
   `retry {ticket.retry_count} / {spec.max_verify_retries}`. The column was written only when the DAG
   was frozen, so a Phase A repair the Worker counted in its own landed-ticket ledger did not appear
   here. That was a *Hub ingest* gap, not a console gap, and the M4→M2 ingest named here now exists:
   `TicketStatusChangedEvent::repair_count` carries the Worker's count on the two retry edges
   (`VerifyingTicket → Running`, `MergingIntegration → Running`) and nothing else, and
   `Db::transition_ticket` writes it into `tickets.retry_count` only when it is present, so a
   repair-free (or replayed) report can never reset the number. The console still needed no change.

3. **The WSL warning is hidden, not faked, until the wire exists.** The advertised
   `worker_warning` frame has no `HubEvent` variant, and `docs/specs/m5-panel-web.md` §Implementation
   Decisions §1 lists it as if it did. Adding it end to end needs four things at once:
   - a `WorkerEvent::WslMountWarning` variant in `panel-protocol` (with the schema and the generated
     `.d.ts`, so `GLOSSARY.md`'s "single source of truth" holds),
   - `worktree_mgr` emitting it when `detect_wsl_mnt_path` fires (it already builds the struct),
   - `panel-hub` ingesting it and publishing `HubEvent::WorkerWarning`,
   - `packages/panel-web/src/api/events.ts` validating the frame and the store keeping it.

   Until all four land, `FleetMonitor` takes `EnvWarning[]` in exactly
   `WslMountWarning`'s field shape (`code`, `repo_path`, `mount_root`, `drive_letter`, `wsl_kernel`,
   `message`, `remediation`) and the shell passes none, so the banner does not render. No default, no
   sample, no "assume no warning": a banner that appears from nowhere would be worse than a view that
   is honestly missing one input. `WSL_MNT_WARNING_CODE` stays exported so the frame's producer and
   this view agree on the code the day it lands.

4. **A session ended while the console was offline leaves a phantom.** `SseStore::loadSnapshot`
   re-reads cards, projects, briefs, rounds and tickets on every (re)connect, but *not* the agent
   fleet: the Hub persists no session list and exposes no fleet read route (`crates/panel-hub/src/
   lib.rs`, the web island), and `session_ended` is the only frame that ever removes a row from
   `agentFleetById`. So a `session_ended` the console missed is a row it keeps until the page reloads.
   The heal this ADR cannot ask for needs a Hub-side fact first: a persisted (or replayed) record of
   live sessions plus a `GET` route over it, added to the route table in `crates/panel-hub/src/lib.rs`
   — which is M2's surface, not the console's. Until it lands, `api/sse_store.ts` says so instead of
   claiming a whole-projection heal.

   The fleet's two per-session actions are in the same position, and this is their record. Ticket 19
   AC3 asks `FleetMonitor` to render `Inject Feedback` and `Abort Session` for managed sessions; both
   controls render **disabled**, with the reason on screen, because the Hub's web island has no
   session route at all — `HubCommand::AbortSession` leaves only from a reconcile
   (`crates/panel-hub/src/lib.rs`). Deleting the controls would hide a ticket requirement; faking
   them would be worse. The route is M2's to add over the commands that already exist, and until it
   does, these two buttons are the console's honest shortfall rather than a rendering bug.

5. **`Unmanaged · Terminal <cwd>` cannot be spelled yet.** `docs/specs/m5-panel-web.md` §Implementation
   Decisions §2 asks for the session's working directory in the unmanaged tag; `AgentHeartbeatEvent`
   carries `active_tool`, `managed`, `reported_at_ms`, `session_id` and `state` and nothing else. The
   L1 bridge knows the `cwd` (`config.cwd`) but no field carries it, so the tag reads
   `Unmanaged · Terminal`. The missing field and the missing frame in (3) are the same kind of gap and
   should land together, because both are "the daemon knows something the protocol has no slot for",
   and the fleet heal in (4) is the third: all three are Hub- or protocol-side facts the console
   cannot reach.

6. **The `VerifyReport` log tail stays one line, for now.** `docs/specs/m5-panel-web.md` US#12 asks
   for "expandable VerifyReport command outputs"; `PipelineDagBoard` renders each command's
   `log_tail` inside its `<td>` and it is never expandable. **Deferred, not forgotten.** It is a
   usability gap, not a correctness one — every command, exit code, duration, owned path, the
   `ContractDiffSummary` and the file statistics are rendered, so the chain of evidence is readable
   without it — and the fix is a view change inside ticket 19's own owned path
   (`packages/panel-web/src/views/PipelineDagBoard.tsx`): a `<details>` around the tail. Recording it
   here is what keeps it from being re-found as a surprise in a later review.

7. **The console's hand-copied wire vocabulary is M1's to generate, and no ticket owns it yet.**
   `packages/panel-web/src/views/SpecStudio.tsx` declares `CARD_OPTION_APPROVE_AND_FREEZE`,
   `CARD_OPTION_REJECT_AND_RE_EXPLORE`, `CARD_OPTION_REFINE_MCP_SOLUTION`, `CARD_OPTION_RETRY_MCP`,
   `CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL` and `ACCEPT_AND_MERGE_OPTION` as string literals, because
   `export_schemas` emits types and not constants. `api/hub_rest.ts` is in the same position for the
   Hub's HTTP envelopes. **Deferred, with an owner this time:** the constants belong to M1's
   `export_schemas` (one `const` per `AttentionOption::option_id` the Hub routes, regenerated with
   the rest of `schemas/typescript/`), which is the only way "the Rust types are the single source of
   truth" (`GLOSSARY.md` §1) stays true for values as well as shapes. Until that ticket exists the
   literals are checked instead of trusted: both Rust route tests resolve through the same option ids
   the console sends (`web_api`'s Tier 2 and Stage 2 gate tests) and the values are identical today.
   Recording it here is deliberate — otherwise this ADR's definition of done has no owner, and the
   next contract change finds a third copy of the vocabulary by accident.

8. **The round-5 triage, kept current.** The whole-branch review's minor list was re-read against
   the code in round 5 and is now split three ways, so the next reader knows which items are open and
   which are decisions:
   - **Fixed in place, not deferred:** the Tier 2 approval card's comment no longer claims a bridge
     would hold the gated call open; the Tier-2 `DecisionReply` contradiction is resolved (that card
     gets no reply at all, see decision 9); the resume pipeline is one helper for both resolve routes
     (`TicketScheduler::record_resolutions`); and `selectOpenCards` now applies the `status == "open"`
     filter its name promised, instead of every view re-deciding it.
   - **Delivered instead of deferred:** the Tier 2 approval half of m6 US8, which round 5 called the
     one item that must not ship ownerless — `docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`
     is its record and its owner.
   - **Still deferred, with the reason unchanged:** the fleet-snapshot heal (decision 4), the disabled
     `Inject Feedback`/`Abort Session` controls (decision 4), the WSL banner and `Unmanaged ·
     Terminal <cwd>` (decisions 3 and 5), the non-expandable `log_tail` (decision 6), the hand-copied
     `CARD_OPTION_*`/`hub_rest` vocabulary (decision 7, M1's `export_schemas`), and the test-only,
     style-only and perf-only items. Ticket identity being `ticket_id` alone is now deferred **with a
     named shape** (a `brief_id` on the Stage 3 status events) in ADR-0009's "Recorded, not fixed
     here", together with the note that these repair commits reach outside tickets 15-19's
     `owned_paths`.

9. **A Tier 2 card is not replied to.** `TicketScheduler::reply_to_worker` returns early for
   `AttentionKind::Tier2ApprovalGate`: the card registered no ask waiter, so a `DecisionReply` naming
   its session would be delivered to that session's oldest open `/ipc/v1/human/ask` and the real
   answer to that question would then be dropped as misaddressed. The Escalation Resume carries the
   decision, and the approved operation on it is the Worker's one-shot grant
   (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).

## Consequences

- Ticket 19's AC2 (`AcceptanceBundle` rendered, `Sign-off & Merge` enabled) is reachable in the
  shipped console, and is tested at both seams: `panel-hub`'s route test and the shell's
  `AppNavigation` test over a live `SseStore`.
- Ticket 19's AC1 retry counter is honest: the number is the Hub's persisted one, and with
  `repair_count` ingested it now advances on every Phase A/B repair the Worker actually spent.
- Ticket 19's AC3 WSL banner is *not* achieved end to end. The view and its input type are ready, the
  producer is not. This ADR is that gap's record; the wiring above is the definition of done.
- The M5 spec's frame list is corrected (see the erratum under §Implementation Decisions §1) so the
  next reader does not implement `acceptance_bundle_ready` or `worker_warning` against a Hub that does
  not publish them, and its `worker_proposal_issues` field is marked absent from
  `ComparisonReport`. The same erratum is repeated where §Solution §5 and §Testing Decisions §2 still
  promise the banner and the frame.
- The console's snapshot heal is described for what it is: everything the Hub can be re-read for,
  minus the agent fleet, which has no read route to heal from (decision 4).
- Ticket 19 AC3's two fleet actions and m5 US#12's expandable command output are the console's two
  remaining shortfalls, and each is now recorded with the reason it is deferred (decisions 4 and 6)
  rather than left to be rediscovered; the M5 spec carries the erratum at US#12 and at ticket 19's
  AC3, pointing here.
- The hand-copied option ids and Hub DTOs have a named owner (decision 7: M1's `export_schemas`)
  instead of being a tolerated duplicate, so "generate it" is a ticket and not a wish.
- A rejected alternative was to have the console poll the inbox and the brief detail for the bundle
  too: it would show the bundle for *any* brief with one, including a brief whose sign-off was already
  resolved, which is exactly the stale-card problem `docs/specs/m5-panel-web.md` §Problem Statement §3
  exists to avoid.
