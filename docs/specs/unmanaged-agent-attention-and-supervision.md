# Unmanaged Agent Attention, `AnonymousProject` & Workstation Liveness Supervision Spec (`unmanaged-agent-attention-and-supervision`)

> **Status:** Ready for Execution (`/grill-with-docs` Rounds 1–3 Confirmed)
> **Baseline:** `develop`
> **Local Tracker:** `.scratch/unmanaged-agent-attention-and-supervision/{spec.md,issues/*.md}`
> **Related ADRs:** [ADR-0003](../adr/0003-attention-score-is-card-scoped.md) · [ADR-0005](../adr/0005-attention-score-is-an-additive-weighted-sum.md) · [ADR-0006](../adr/0006-decisions-are-delivered-by-the-ask-identity.md) · [ADR-0017](../adr/0017-unbounded-implement-flow-sessions-and-reconcile-safety.md) · [ADR-0018](../adr/0018-unmanaged-agent-attention-and-liveness-supervision.md)
> **Glossary & Tracker:** [GLOSSARY.md](../../GLOSSARY.md) · [docs/agents/issue-tracker.md](../agents/issue-tracker.md)

---

## 1. Problem Statement

Coding agents started manually or autonomously outside the platform's Stage 1–4 `RequirementBrief` pipeline (`UnmanagedAgentSession`, spanning **`pi`**, **OpenCode**, and **Antigravity**) currently suffer from two classes of blind spots across `panel-protocol`, `panel-worker`, `panel-hub`, `pi-panel-bridge`, and `panel-web`:

### A. Inability to Surface Non-Brief Requests & Notifications in `AttentionInbox`
1. **No control-plane tools in unmanaged runtimes**: `pi-panel-bridge` registers zero tools whenever `PANEL_PROFILE` is unset, and neither OpenCode nor Antigravity (`agy`) has an `UnmanagedAgentBridge` exposing `ask_human_decision` or `notify_human`.
2. **Hard `RequirementBrief` coupling drops brief-less events**: `AttentionCard.brief_id` is a non-optional `String` in `panel-protocol`, and `panel-hub`'s `on_human_decision_requested` silently discards (`return Ok(Vec::new())`) any `HumanDecisionRequestedEvent` that cannot resolve a `brief_id`.
3. **Unbound directory blind spot & dropped `cwd` labels**: `UnmanagedAgentSession` instances started outside `worker.toml`'s bound `[[projects]]` have no fallback `Project` container on `panel-hub`, and `panel-worker::local_ipc::forwarded_cwd` drops paths outside bound repositories to `None` because `home_dir` is anchored to `repo_root.parent()` rather than OS `$HOME`.

### B. Missing Liveness, Interactive Idle & Long-Running Tool Supervision
4. **No `Idle` run state & unclosed `agent_sessions` rows**: `AgentRunState` lacks `Idle`, leaving interactive sessions stuck in `Starting` or `Running` between turns; even on graceful `session_shutdown` (`state: "completed"`), `handle_heartbeat` never emits `SessionEnded`, leaving `agent_sessions.ended_at_ms` permanently `NULL`.
5. **Silent process crashes vs false-positive heartbeat timeouts**: If an unmanaged agent dies via `SIGKILL`, OOM, or terminal crash, `session_shutdown` never runs and no alert reaches `AttentionInbox`. Conversely, event-hook runtimes (such as Antigravity `hooks.json`) execute no hook scripts while idle or mid-tool, so a naive Hub heartbeat TTL would falsely flag >1-hour tool executions, overnight idle terminals, or transient workstation network drops as crashes.
6. **No interactive-idle or >1-hour tool execution visibility**: Commanders stepping away from a workstation receive neither an `AttentionInbox` notice when a long turn finishes into interactive `Idle` nor an alert when a single tool execution hangs past an hour, and unmanaged sessions lack Cold Resume semantics (`ADR-0017`) so stale cards from exited sessions must auto-supersede cleanly.

---

## 2. Confirmed Architectural Decisions (`ADR-0018`)

### D-UA1. Supported Unmanaged Runtimes, Zero-Config Onboarding & Tool Contracts
- **First-class runtimes (`AgentRuntimeKind`)**: `Pi` (`pi`), `OpenCode` (`opencode`), and `Antigravity` (`antigravity` / `agy`).
- **Default auto-onboarding with opt-out**: Global `UnmanagedAgentBridge` plugins installed via `panel-worker install-bridges` (inspected via `panel-worker bridges-status`) automatically connect to `~/.panel/ipc.addr` + `~/.panel/ipc.token` whenever `PANEL_SESSION_ID` is absent and `PANEL_UNMANAGED != "0"`. If `panel-worker` is unreachable, bridges degrade silently and fail open without blocking the local agent.
- **Unmanaged tools & strict L1–L3 sanitization**:
  - `ask_human_decision` (`POST /ipc/v1/human/ask`): blocks awaiting the Commander's `AttentionResolution` in `AttentionInbox`. **Must** continue to require non-empty structured `options` and a matching `recommended_option` (no option-less open-ended prompts). Carries an idempotent `client_ask_id` so the bridge automatically reconnects onto the same open ask if `panel-worker` restarts mid-wait.
  - `notify_human` (`POST /ipc/v1/unmanaged/notify`): non-blocking structured notification (`title`, `message`) surfaced in `AttentionInbox`.
  - No `Tier 2 Blocking Gate` is imposed on unmanaged sessions, and unmanaged sessions remain **non-steerable and non-abortable** from `panel-web` (`POST /api/v1/sessions/{id}/abort` and `/feedback` continue to return `409 Conflict`).
  - Every unmanaged submission (`ask_human_decision`, `notify_human`, and heartbeat `session_label` / `turn_summary`) runs through `panel-worker`'s **full L1 + L2 + L3 `Sanitizer`**, returning HTTP `422` `ViolationEntry` payloads for in-turn self-repair on secrets, private IPs, or `>15` lines of implementation code.

### D-UA2. Brief-less `AttentionCard`, Worktree-Aware Project Matching & Single `AnonymousProject`
- `AttentionCard.brief_id` becomes `Option<String>` (`None` for unmanaged cards), and `AttentionCard` carries optional session provenance (`session_id`, `agent_kind`, `session_cwd`, `session_label`).
- `panel-worker` maps an unmanaged session's `cwd` (resolving manual Git worktrees via `git rev-parse --git-common-dir` / `.git` commondir lookup) to a bound `Project` in `worker.toml` when inside one, using that project's `Sanitizer` (`<REPO_ROOT>/...`).
- When `cwd` does not belong to any bound `Project`, `panel-worker` assigns the deterministic per-Worker **`AnonymousProject`** (`project_id = "anon:<worker_id>"`, `name = "Anonymous Project"`, `is_anonymous = true`) and scrubs `cwd` against real OS `$HOME` (`<HOME>/...`, falling back to `<EXTERNAL>/<basename>` outside `$HOME`) so every card and `FleetMonitor` row clearly identifies the unmanaged working directory without leaking raw host paths.
- `panel-hub` auto-upserts `AnonymousProject` on demand and rejects `RequirementBrief` creation (`POST /api/v1/projects/{id}/briefs`) on any project with `is_anonymous == true` (`422 Unprocessable Entity`).

### D-UA3. `AgentRunState::Idle`, Workstation PID Liveness Probe & Interactive Idle / Long-Tool Alerts
- `AgentRunState` adds `Idle` (`"idle"`, legal transitions: `Starting -> Idle`, `Running <-> Idle`, `Idle -> AwaitingHuman`, `Idle -> Completed | Failed | Aborted`).
- **Runtime bridge architectures**:
  - `pi` (`packages/pi-panel-bridge`) and OpenCode (`~/.config/opencode/plugins/`): in-process JS/TS plugins reporting `pid`, `cwd`, `session_label`, tool start/end (`tool_call_id`, `tool_started_at_ms`), turn completion into `Idle` (`last_turn_duration_ms`, `turn_summary`), periodic heartbeats, and graceful shutdown (`Completed`).
  - Antigravity (`~/.gemini/config/plugins/panel-bridge/`): native plugin bundling `hooks.json` (`SessionStart`, `PreInvocation`, `PreToolUse`, `PostToolUse`, `Stop`) + `mcp_config.json` launching a session-lifetime local Stdio MCP server exposing `ask_human_decision` and `notify_human` while tracking parent `agy` PID liveness.
- **Workstation OS `pid` supervisor (`panel-worker`)**:
  - `panel-worker` persists active unmanaged sessions in `~/.panel/unmanaged-sessions.json` (`0600`) and probes OS `pid` liveness (`kill(pid, 0)` + Linux `/proc/<pid>/stat` start-time guard against PID reuse) every few seconds.
  - **Zero false-positive crashes**: As long as the local `pid` is alive, multi-hour tool calls and overnight `Idle` sessions are never marked crashed.
  - **Unexpected stop (`AttentionKind::UnmanagedUnexpectedStop`)**: If `pid` disappears without a graceful shutdown report (including across `panel-worker` restarts), `panel-worker` emits `UnmanagedUnexpectedStopDetected` (attaching any pending `ask_human_decision` question summary) and `SessionEnded { final_state: Failed }`.
  - **Interactive idle reporting (`AttentionKind::UnmanagedInteractiveIdle`)**: When a session transitions `Running -> Idle` after a turn duration `>= idle_notify_min_turn_secs` (configurable in `worker.toml`, default `0` = report every turn; `ADR-0019` adds worker wall-clock `turn_started_at_ms` fallback when stateless hooks omit duration), `panel-worker` applies non-rejecting in-place redaction (`[REDACTED_SECRET]`, `[REDACTED_ADDR]`, `[REDACTED_CODE_BLOCK: N lines]`, `16 KB` tail-preserving cap) to `turn_summary` (`Last Assistant Message`) and emits an interactive-idle notice without `422` drops.
  - For `AgentRuntimeKind::Pi`, `panel-hub` offers `[CARD_OPTION_REPLY_UNMANAGED_PI, CARD_OPTION_DISMISS_NOTICE]` on `UnmanagedInteractiveIdle` cards and unlocks `POST /api/v1/sessions/{id}/feedback`, routing replies through `panel-worker` (`/ipc/v1/unmanaged/poll-input`) to `pi.sendUserMessage(msg, { deliverAs: "followUp" })`. OpenCode and Antigravity idle cards remain `[CARD_OPTION_DISMISS_NOTICE]` read-only.
  - **Long-running tool monitoring (`AttentionKind::UnmanagedLongTool`)**: When a single tool execution stays active while `pid` is alive past `long_tool_threshold_secs` (configurable in `worker.toml`, default `3600` = 1 hour), `panel-worker` emits a single `UnmanagedLongToolDetected` alert card; dismissing/snoozing (`CARD_OPTION_SNOOZE_LONG_TOOL`) defers the next reminder by another `long_tool_threshold_secs` interval without killing the process.

### D-UA4. No-Cold-Resume Auto-Supersede, Worker-Offline Separation & Tiered Unified `AttentionInbox`
- **Automatic card superseding**:
  - Starting a new turn (`Running`) or ending the session automatically marks any open `UnmanagedInteractiveIdle` card for that `session_id` as `Superseded`.
  - Tool completion or session end automatically marks any open `UnmanagedLongTool` card for that `session_id` as `Superseded`.
  - Graceful session exit (`Completed` / `Aborted`) stamps `agent_sessions.ended_at_ms` and marks any open `UnmanagedHumanQuestion` card for that `session_id` as `Superseded`; abnormal process crash marks any open `UnmanagedHumanQuestion` as `Superseded` and folds its question summary into the replacing `UnmanagedUnexpectedStop` card. Answering an `UnmanagedHumanQuestion` sends `HubCommand::DecisionReply` only and never triggers `DispatchImplementFlow` Cold Resume.
- **Worker-offline single-card guard (`AttentionKind::WorkerOffline`)**:
  - When a `panel-worker` owning live `agent_sessions` stops polling `panel-hub` past `worker_offline_threshold_secs` (default `90s`), `panel-hub` opens a single Worker-scoped `WorkerOffline` alert card (listing affected live session count) rather than fabricating per-session crash cards. When the Worker reconnects and `ReconcileSnapshot` confirms sessions are still alive, `WorkerOffline` auto-transitions to `Superseded`.
- **Unified `AttentionInbox` ranking & UX**:
  - Single unified `AttentionInbox` sorted by `priority_score` (`ADR-0005` extended):
    1. **Blocking / Critical Tier**: `UnmanagedHumanQuestion`, `UnmanagedUnexpectedStop`, and `WorkerOffline` carry blocking-tier weights on par with single-ticket Stage 3 blocked questions / `DegradedRecovery`.
    2. **Warning Tier**: `UnmanagedLongTool` ranks below blocking decisions.
    3. **Notice Tier**: `UnmanagedNotification` and `UnmanagedInteractiveIdle` rank below all blocking/warning cards and group into homogeneous `QuickBatch` dismiss batches (`CARD_OPTION_DISMISS_NOTICE`, excluding `CARD_OPTION_REPLY_UNMANAGED_PI`).
  - `AttentionInbox` provides `All` / `Blocking` / `Alerts & Notices` filter chips (preserving `QuickBatch` `exclude_card_ids` safety for filtered-out cards), renders `[Runtime] · [Project / Anonymous Project] · [<cwd>] · [session_label]` provenance chips, routes `Inspect` on brief-less cards to `#/fleet?session={session_id}`, and displays `Anonymous Project` at the bottom of `Sidebar` (without "New Brief") only while active sessions or open cards exist.

---

## 3. Ticket Index (`.scratch/unmanaged-agent-attention-and-supervision/issues/`)

| # | Ticket | Status | Blocked by |
| :-: | :--- | :--- | :--- |
| 01 | `01-protocol-unmanaged-attention-idle-and-supervision-contracts.md` | `ready-for-agent` | — |
| 02 | `02-worker-unmanaged-ipc-pid-supervisor-and-sanitizer.md` | `ready-for-agent` | 01 |
| 03 | `03-hub-anonymous-project-unmanaged-cards-and-offline-monitor.md` | `ready-for-agent` | 01 |
| 04 | `04-bridges-pi-opencode-antigravity-and-installer.md` | `ready-for-agent` | 01, 02 |
| 05 | `05-panel-web-unmanaged-inbox-anonymous-project-and-fleet.md` | `ready-for-agent` | 01, 03 |
| 06 | `06-e2e-unmanaged-supervision-and-docs-sync.md` | `ready-for-agent` | 02, 03, 04, 05 |

---

## 4. Verification Gate

- `cargo run -p panel-protocol --bin export_schemas -- --check`
- `bash scripts/test-all.sh` (fmt, clippy `-D warnings`, workspace Rust tests + E2E, pnpm typecheck + Vitest + Playwright + `panel-web` build)
