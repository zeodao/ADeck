# ADR 0013 — Tier 2 approval blocks the `tool_call` in place, keeping ADR-0009's one-shot grant as timeout fallback

- Status: accepted
- Date: 2026-11-30
- Supersedes the "refuse the turn and rely solely on Escalation Resume" constraint in `docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md` and `docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`

Refusing a gated Tier 2 shell command (`git push`, `git reset --hard`, `git config`, etc.) and restarting a fresh `pi` session via Escalation Resume discards the live agent's working context and forces it to re-read the repository. We upgrade `POST /ipc/v1/tier2/gate-check` to hold the `tool_call` open in place until the Commander decides, while retaining ADR-0009's one-shot `(brief_id, ticket_id, command)` grant as the fallback when a decision arrives after the wait times out or the Worker restarts.

## Decision

1. **In-place blocking primary path**: When `local_ipc::Tier2Policy::evaluate` grades a Stage 3 shell command as `await_human_approval`, `POST /ipc/v1/tier2/gate-check` registers a process-unique `gate_id` waiter in `DecisionInbox`, emits `Tier2ApprovalRequested` carrying `gate_id` and `brief_id`, and suspends the HTTP response (up to `600s`, matching `/ipc/v1/human/ask`). When the Commander resolves the `Tier2ApprovalGate` card, `panel-hub` sends `HubCommand::DecisionReply` carrying `answer_to: Some(HumanAskIdentity { session_id, ask_id: Some(gate_id) })`; the Worker wakes the waiting `gate-check` request with `allow` or `deny`, and `pi-panel-bridge` lets the live `tool_call` proceed (or blocks it) in place without restarting the session.
2. **Fail-closed timeout + late-approval fallback**: If the `600s` wait expires or the Worker restarts before an answer arrives, `gate-check` returns `deny` (`timed_out`) so nothing ever fails open. If the Commander approves the open card afterwards, `panel-hub` still sends the Escalation Resume carrying `tier2_approval` (scoped by `brief_id` + `ticket_id` + normalized command), and the Worker's one-shot `Tier2Approvals` ledger lets the replacement session execute the approved command once — so a late decision is never lost.
3. **Hard boundary for `owned_paths`**: Out-of-bounds `write`/`edit` calls outside a ticket's `owned_paths` are **never** held open for human approval; `pi-panel-bridge` hard-denies them immediately so the agent corrects its scope without interrupting the Commander.

## Consequences

- `TicketScheduler::reply_to_worker` no longer skips `AttentionKind::Tier2ApprovalGate` when `card.answer_to` carries a `gate_id`; because the reply is addressed by exact `gate_id`, it can never mis-deliver into an unrelated `/ipc/v1/human/ask` waiter (resolving ADR-0008 §9's original concern).
- `pi-panel-bridge`'s `tool_call` hook must use a generous HTTP client timeout (`> 600s`, e.g. `630s`) on `POST /ipc/v1/tier2/gate-check` so the bridge does not abort a pending approval prematurely.
