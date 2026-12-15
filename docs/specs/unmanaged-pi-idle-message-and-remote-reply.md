# Unmanaged Interactive-Idle Last Assistant Message Push & `pi`-Scoped Remote Reply Spec (`unmanaged-pi-idle-message-and-remote-reply`)

> **Status:** Ready for Execution (`/grill-with-docs` Rounds 1–2 Confirmed)
> **Baseline:** `develop`
> **Local Tracker:** `.scratch/unmanaged-pi-idle-message-and-remote-reply/{spec.md,issues/*.md}`
> **Related ADRs:** [ADR-0005](../adr/0005-attention-score-is-an-additive-weighted-sum.md) · [ADR-0018](../adr/0018-unmanaged-agent-attention-and-liveness-supervision.md) · [ADR-0019](../adr/0019-unmanaged-pi-idle-message-and-remote-reply.md)
> **Glossary & Tracker:** [GLOSSARY.md](../../GLOSSARY.md) · [docs/agents/issue-tracker.md](../agents/issue-tracker.md)

---

## 1. Problem Statement

Under `ADR-0018`, `AttentionKind::UnmanagedInteractiveIdle` (`非托管 · 交互空闲`) suffers from four practical gaps that prevent the Commander from smoothly monitoring and taking over active unmanaged sessions during mid-term repository onboarding:

1. **Missing `Last Assistant Message` across bridges**:
   - `pi-panel-bridge` ignores `AgentEndEvent.messages` in `host.on("agent_end", ...)` and never populates `turn_summary`.
   - `panel-unmanaged-bridge`'s OpenCode plugin reads `event.properties?.summary` on `session.idle` without aggregating the assistant text streamed during the turn.
   - `panel-unmanaged-bridge`'s Antigravity `hook-runner.ts` checks snake_case keys (`hook_event_name`, `stop_reason`, `tool_name`) instead of Antigravity's actual protojson camelCase keys (`hookEventName`, `terminationReason`, `toolCall`, `transcriptPath`), reports `turn_duration_ms = 0`, and never extracts the final assistant response from `transcriptPath`.
   - Consequently, `panel-hub` almost always falls back to rendering `"Turn finished; session is now idle."`.
2. **Post-turn `422` `Sanitizer` rejection drops `Idle` transitions**:
   - `POST /ipc/v1/unmanaged/heartbeat` currently runs strict rejecting `scrub_artifact` over `turn_summary`. Unlike `ask_human_decision` or `notify_human` (where the LLM is mid-turn and self-repairs on `422`), `Idle` is reported *after* the agent loop ends. Any `>15`-line code block, private IP, or token-like string in the final assistant reply causes `panel-worker` to reject the entire `Idle` heartbeat with `422`.
3. **`30s` default idle threshold hides quick follow-up turns**:
   - `DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS = 30` suppresses `UnmanagedInteractiveIdle` cards whenever an agent finishes a `< 30s` turn (including turns where the agent asks a plain-text clarifying question without calling `ask_human_decision`), and `panel-worker` does not measure `Running -> Idle` wall-clock turn duration itself when stateless hook bridges omit `last_turn_duration_ms`.
4. **No remote reply path to take over idle unmanaged `pi` sessions**:
   - While long-term execution converges on `RequirementBrief`, mid-term workflows require stepping into existing interactive `pi` sessions directly from `AttentionInbox` (or `FleetMonitor`) without switching terminals. Currently both `AttentionInbox` (`Dismiss`-only) and `POST /api/v1/sessions/{id}/feedback` (`409 SessionNotManaged`) block remote replies to unmanaged `pi` sessions, and `pi-panel-bridge` only reads `~/.panel/ipc.addr` once at startup rather than dynamically re-discovering `panel-worker` across daemon restarts.

---

## 2. Confirmed Architectural Decisions (`ADR-0019`)

### D-UP1. Every-Turn `UnmanagedInteractiveIdle` & Worker Wall-Clock Duration Fallback
- `DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS` changes from `30` to `0` (still configurable via `idle_notify_min_turn_secs` in `worker.toml`).
- `UnmanagedSessionRecord` tracks `turn_started_at_ms: Option<i64>` whenever a session enters or runs in `AgentRunState::Running`. On `Running -> Idle`, if the bridge omits `last_turn_duration_ms` (or reports `0` from a stateless hook while `turn_started_at_ms` was recorded), `panel-worker` computes `reported_at_ms.saturating_sub(turn_started_at_ms)` as the effective turn duration.
- Because `panel-hub` auto-supersedes prior `UnmanagedInteractiveIdle` cards for the same `session_id` on new `Idle` reports, new `Running` turns, and session termination, each idle unmanaged session holds at most **one** live snapshot card in `AttentionInbox`.

### D-UP2. Full `Last Assistant Message` Extraction Across `pi`, OpenCode & Antigravity
- **`pi` (`packages/pi-panel-bridge`)**: On `agent_end` (`AgentEndEvent.messages`), extract the full visible text of the final assistant message in the turn (excluding thinking/reasoning blocks and raw tool call/result blocks; if the final entry carries no visible text, fall back to the most recent non-empty assistant text in that turn).
- **OpenCode (`packages/panel-unmanaged-bridge/src/opencode.ts`)**: Track assistant text parts from `message.updated` / `message.part.updated` across the active turn, assemble the final visible assistant message text on `session.idle` (falling back to `event.properties.summary` when no message parts were observed), and reset turn state after reporting `Idle`.
- **Antigravity (`packages/panel-unmanaged-bridge/src/antigravity/hook-runner.ts`)**: Parse protojson camelCase fields (`hookEventName`, `terminationReason`, `toolCall`, `transcriptPath`, `fullyIdle`) while preserving backward compatibility with snake_case fixtures; on `Stop` (`NO_TOOL_CALL` / terminal stop), read `transcriptPath` JSONL from the tail and extract the final visible assistant message text.

### D-UP3. Non-Rejecting In-Place Redacting `Sanitizer` & `16 KB` Tail-Preserving Cap
- Before running strict `scrub_artifact` on `UnmanagedHeartbeatRequest`, `panel-worker` sanitizes `turn_summary` (`Last Assistant Message`) **in place without returning `422`**:
  1. Normalize host paths (`<REPO_ROOT>`, `<WORKTREES_DIR>`, `<HOME>`).
  2. Fold `>15` contiguous implementation lines (L3) in place into `[REDACTED_CODE_BLOCK: <N> lines]` while keeping surrounding prose, lists, contract signatures, and trailing questions intact.
  3. Mask L1 credentials/high-entropy secrets as `[REDACTED_SECRET]` and L2 private IPs / internal hostnames as `[REDACTED_ADDR]`.
  4. Enforce a `16 KB` (`16,384` UTF-8 byte / char-boundary-safe) tail-preserving cap: payloads exceeding `16 KB` drop leading text and prepend `[…truncated head, showing last 16 KB]\n` so the concluding summary or question at the end of the message is always preserved.
- Agent-invoked tools (`ask_human_decision` and `notify_human`) retain strict `422` `ViolationEntry` validation for in-turn self-repair.

### D-UP4. `pi`-Scoped Remote Reply (`AttentionInbox` Inline Reply + `FleetMonitor` `InjectFeedback`)
- **Protocol & Hub**:
  - Add `CARD_OPTION_REPLY_UNMANAGED_PI = "reply_unmanaged_pi"`.
  - When `UnmanagedInteractiveIdleReportedEvent.agent_kind == Some(AgentRuntimeKind::Pi)`, `panel-hub` attaches `[CARD_OPTION_REPLY_UNMANAGED_PI, CARD_OPTION_DISMISS_NOTICE]` to the `UnmanagedInteractiveIdle` card while retaining Notice-tier ranking (`stage_weight = 0.1`, `All` and `Alerts & Notices` categories, and `QuickBatch` grouping on `CARD_OPTION_DISMISS_NOTICE` so `RequirementBrief` gates and `ask_human_decision` cards always rank higher). OpenCode and Antigravity idle cards retain `[CARD_OPTION_DISMISS_NOTICE]` only.
  - Resolving an `UnmanagedInteractiveIdle` card with `CARD_OPTION_REPLY_UNMANAGED_PI` requires a non-empty `note`, verifies the target `agent_sessions` row is still live (`409 SessionEnded` if ended) and `agent_kind == Some(Pi)`, transitions the card to `Resolved`, and enqueues `HubCommand::InjectFeedback { session_id, message: note }`.
  - `POST /api/v1/sessions/{session_id}/feedback` (`inject_feedback`) permits live unmanaged sessions with `agent_kind == Some(AgentRuntimeKind::Pi)` and continues returning `409 SessionNotManaged` for unmanaged OpenCode/Antigravity sessions.
- **Worker & `pi-panel-bridge` Delivery**:
  - Add local IPC endpoint `POST /ipc/v1/unmanaged/poll-input` (`LocalIpcRequest::UnmanagedPollInput` / `LocalIpcResponse::UnmanagedInputBatch`).
  - When `panel-worker` receives `HubCommand::InjectFeedback`, it checks `SessionRegistry` (managed L2 RPC steer) first, and otherwise routes the message into a per-session unmanaged `pi` input queue (waking any parked long-poll waiter immediately; clearing unread queues on session end).
  - In unmanaged mode, `pi-panel-bridge` dynamically re-discovers `~/.panel/ipc.addr` + `~/.panel/ipc.token` on each IPC call, runs an unref'd background poller against `/ipc/v1/unmanaged/poll-input`, and delivers each message via `host.sendUserMessage(message, { deliverAs: "followUp" })` — immediately triggering a new turn when `Idle`, or safely queuing behind an active run if local terminal input raced ahead.
- **`panel-web` UX**:
  - `AttentionInbox` preserves multi-line formatting (`whitespace-pre-wrap break-words`) inside `ExpandableText` (collapsed by default with `Show more / Show less`), and renders an inline reply input + `Send` action (`Ctrl/Cmd+Enter`) alongside `Dismiss` on `pi` `UnmanagedInteractiveIdle` cards.
  - `FleetMonitor` enables the feedback composer for live unmanaged `pi` sessions (`agent_kind === "pi"`), keeping `Abort` disabled for all unmanaged sessions and keeping OpenCode/Antigravity unmanaged sessions read-only.

### D-UP5. Real Local `pi` CLI End-to-End Verification
- `tests/e2e` must include a deterministic automated integration test that spawns the real local `@earendil-works/pi-coding-agent` CLI binary (`packages/pi-panel-bridge/node_modules/.bin/pi`) with `packages/pi-panel-bridge` loaded in unmanaged mode against an in-process `127.0.0.1` OpenAI-compatible mock LLM HTTP server + real `panel-worker` + real `panel-hub`, verifying Turn 1 full message push + L3 in-place redaction → remote reply via Hub REST → real `pi.sendUserMessage` Turn 2 wake-up & refreshed idle card → graceful shutdown `Superseded`.

---

## 3. Ticket Index (`.scratch/unmanaged-pi-idle-message-and-remote-reply/issues/`)

| # | Ticket | Status | Blocked by |
| :-: | :--- | :--- | :--- |
| 01 | `01-protocol-unmanaged-pi-command-poll-and-idle-reply-contracts.md` | `ready-for-agent` | — |
| 02 | `02-worker-redacting-idle-sanitizer-zero-threshold-and-pi-input-queue.md` | `ready-for-agent` | 01 |
| 03 | `03-hub-unmanaged-pi-idle-reply-and-inject-feedback.md` | `ready-for-agent` | 01 |
| 04 | `04-bridges-last-assistant-message-and-pi-remote-reply.md` | `ready-for-agent` | 01, 02 |
| 05 | `05-panel-web-multiline-idle-message-inline-pi-reply-and-fleet.md` | `ready-for-agent` | 01, 03 |
| 06 | `06-e2e-real-local-pi-cli-roundtrip-and-docs-sync.md` | `ready-for-agent` | 02, 03, 04, 05 |

---

## 4. Verification Gate

- `cargo run -p panel-protocol --bin export_schemas -- --check`
- `bash scripts/test-all.sh` (fmt, clippy `-D warnings`, workspace Rust tests + E2E including real local `pi` CLI test, pnpm typecheck + Vitest + Playwright + `panel-web` build)
