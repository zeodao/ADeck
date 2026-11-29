# ADR 0008 — The console reads what the Hub persists; three facts it still cannot read

- Status: accepted
- Date: 2026-07-15
- Amends `docs/specs/m5-panel-web.md` (§Implementation Decisions §1 frame list, §2 unmanaged tag,
  §Solution §3 item 3 and §4 item 2)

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
   `retry {ticket.retry_count} / {spec.max_verify_retries}`. The column is currently written only when
   the DAG is frozen, so a Phase A repair the Worker counted in its own landed-ticket ledger does not
   appear here yet. That is a *Hub ingest* gap, not a console gap: the fix is for
   `WorkerEvent::TicketStatusChanged`/`TicketSucceeded` to carry the Worker's repair count and for the
   Hub to write it, which belongs to M2/M4, and the console needs no change when it lands.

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

4. **`Unmanaged · Terminal <cwd>` cannot be spelled yet.** `docs/specs/m5-panel-web.md` §Implementation
   Decisions §2 asks for the session's working directory in the unmanaged tag; `AgentHeartbeatEvent`
   carries `active_tool`, `managed`, `reported_at_ms`, `session_id` and `state` and nothing else. The
   L1 bridge knows the `cwd` (`config.cwd`) but no field carries it, so the tag reads
   `Unmanaged · Terminal`. The missing field and the missing frame in (3) are the same kind of gap and
   should land together, because both are "the daemon knows something the protocol has no slot for".

## Consequences

- Ticket 19's AC2 (`AcceptanceBundle` rendered, `Sign-off & Merge` enabled) is reachable in the
  shipped console, and is tested at both seams: `panel-hub`'s route test and the shell's
  `AppNavigation` test over a live `SseStore`.
- Ticket 19's AC1 retry counter is honest: the number is the Hub's persisted one. Until M2 writes it,
  a repaired ticket reads `retry 0 / 3` because that is what the Hub recorded — visible gap, no
  fabricated agreement.
- Ticket 19's AC3 WSL banner is *not* achieved end to end. The view and its input type are ready, the
  producer is not. This ADR is that gap's record; the wiring above is the definition of done.
- The M5 spec's frame list is corrected (see the erratum under §Implementation Decisions §1) so the
  next reader does not implement `acceptance_bundle_ready` or `worker_warning` against a Hub that does
  not publish them, and its `worker_proposal_issues` field is marked absent from
  `ComparisonReport`.
- A rejected alternative was to have the console poll the inbox and the brief detail for the bundle
  too: it would show the bundle for *any* brief with one, including a brief whose sign-off was already
  resolved, which is exactly the stale-card problem `docs/specs/m5-panel-web.md` §Problem Statement §3
  exists to avoid.
