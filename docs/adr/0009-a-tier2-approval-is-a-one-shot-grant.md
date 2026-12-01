# ADR 0009 — A Tier 2 approval is a one-shot grant keyed by ticket and command

- Status: accepted
- Date: 2026-11-30
- Amends `docs/specs/m1-panel-protocol.md` (`AttentionCard`, `AttentionResolution`: the
  `tier2_approval` field). Completes the gap `docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md`
  records as "no ticket owns that seam".
- Satisfies `docs/specs/m6-agent-plugins.md` US8 ("pause for my explicit Tier 2 approval in
  `panel-web`") on the shipped path, so that spec needs no amendment: the approval is paused for and
  recorded, and it lands as a one-shot grant on the Escalation Resume, which is the only shape the
  spec's own words require. The held-open `tool_call` stays unowned (`docs/adr/0006-…`, §Consequences
  below).

## Context

`docs/adr/0006-…` fixed the *delivery* of an escalation's answer: the Hub's `Blocked → Running` edge
re-dispatches the ticket with the Commander's `AttentionResolution` on the directive, and the Worker
prompts the replacement session from it. m6 US8's approval half stayed dead anyway, and round 5 of
the review found why: `panel_worker::local_ipc::Tier2Policy::evaluate` was stateless.

So the loop closed on itself. A Stage 3 agent asked to run `git push`; the gate answered
`await_human_approval` and the L1 bridge refused the call for the turn
(`packages/pi-panel-bridge/src/tool-call-guard.ts`); the Commander allowed it; the Hub resumed the
ticket with the answer, whose prompt says "act on that answer"; the resumed agent re-issued the
identical command, the freshly started Worker graded it `await_human_approval` **again**, opened a
second identical card, took the row `Running → Blocked`, and the guard refused the call again. The
approved command ran on no path. Nothing failed open — a ticket that needs a Tier 2 command either
landed without it or failed visibly — but "pause for my explicit Tier 2 approval" was not
executable.

Two shapes were available. (a) Hold the gated `tool_call` open and answer it from the Commander's
`DecisionReply`: no waiter exists on the Worker side (the gate check answers synchronously), so this
needs a new wait register in `POST /ipc/v1/tier2/gate-check`, a later-than-the-response answer, and
the bridge holding the tool call across turns — an M1 protocol change plus an L1 turn-lifecycle
change. (b) Give the approval somewhere to live, so the *resumed* session's identical command is
allowed once.

## Decision

The Commander's allow travels with the operation it approves, and the Worker spends it once:

```
tier2 gate check ──▶ Tier2ApprovalRequested ──▶ AttentionCard { kind: Tier2ApprovalGate,
                                                                tier2_approval: Some({ ticket_id, tool_name, target }) }
                                                        │
                                     Commander allows ────┤  AttentionResolution { tier2_approval: Some(…) }
                                     Commander refuses ───┤  AttentionResolution { tier2_approval: None }
                                                        │
        Escalation Resume (DispatchTicket::resume) ─────▶ panel_worker::local_ipc::Tier2Approvals::grant
                                                        │
   resumed session re-issues the command ──▶ gate-check ──▶ evaluate() consumes the grant → allow, once
```

1. **The operation is on the card, and on the resolution only when it was allowed.**
   `AttentionCard::tier2_approval` is `Some` on a `Tier2ApprovalGate` card and `None` on every other
   kind; `panel_hub::web_api::resolution_for` echoes it onto `AttentionResolution::tier2_approval`
   **filtered by the approve option**, so `Some` unambiguously means "the Commander allowed this".
   The Worker therefore never learns the Hub's option vocabulary
   (`CARD_OPTION_TIER2_APPROVE`, whose codegen ownership stays M1's per ADR-0008 §7).
2. **The Worker keeps a one-shot ledger, keyed by `(ticket_id, command signature)`.**
   `Tier2Approvals` holds one grant per key; the signature is the tool name lower-cased plus the
   command in one normal form, so `git  push` and `git push` are the same operation and
   `git push --force` is not. That normal form is *both* sides' now: `local_ipc::normalize_command`
   drops shell quoting (quotes and backslashes, a backslash-escaped space staying a space) and
   collapses every whitespace run, and `pi-panel-bridge`'s `tool-call-guard.ts::normalizeCommand` is
   the same function, with both tests asserting the same fixture table. The bridge decides only
   whether to ask, so a spelling the two disagreed on would be one the bridge gates and the Worker
   allows (no card), or one the bridge never asks about (no gate at all).
   `Tier2Policy::evaluate` takes the ledger, consults the forbidden list first, and turns
   `await_human_approval` into `allow` exactly once — consuming the grant. A second identical command
   gates again, a different command gates, and the same command on another ticket gates. No grant
   means no change: every other command is graded exactly as before.
3. **The Escalation Resume is the grant's delivery path; a Tier 2 card gets no `DecisionReply`.**
   The card has no ask waiter, and a `DecisionReply` naming its session (`ask_id: None`) would be
   delivered by the ADR-0006 session-only rule to that session's *oldest open*
   `/ipc/v1/human/ask` — answering an unrelated question and dropping that question's real answer.
   So `TicketScheduler::reply_to_worker` returns early for `AttentionKind::Tier2ApprovalGate`, and
   the directive that already carries the answer carries the approval too. The daemon still arms the
   ledger from either path (`HubCommand::DispatchTicket::resume` always, `HubCommand::DecisionReply`
   when a resolution carries an approval), and a reply that carries one is never handed to the ask
   inbox. The `DecisionReply` arm is **unreachable from the shipped Hub** — it is defence in depth,
   kept so that a Hub which did reply could not deliver an approval into an unrelated ask — and both
   the arm and its test
   (`a_tier2_approval_on_a_reply_arms_the_gate_and_answers_no_ask`) say so at the code.
4. **The grant is recorded before the "is that session still running?" question.** An approval is for
   that ticket's operation, not for one process: a live session that the resume leaves alone still
   gets the approval armed, and an ended one is replaced by the session that spends it. The resumed
   prompt names the approved command and says to issue it once
   (`panel_worker::verify_loop::stage3_resume_prompt`), because "act on that answer" alone does not
   tell an agent that the command it was refused is now allowed.

## Consequences

- m6 US8's observable requirement is met on the shipped path: the Commander is paused for, the
  approval is recorded, and the approved operation runs exactly once in the session the Hub resumes —
  with no second card, no permanent stall, and every other command still gated
  (`local_ipc`'s `an_approved_tier2_command_runs_once_and_every_other_still_gates`, `a_refused_tier2_command_keeps_gating`;
  `web_api`'s `a_tier2_approval_resumes_the_ticket_with_the_operation_it_allowed`,
  `a_tier2_refusal_resumes_the_ticket_carrying_no_approved_operation`; `daemon`'s
  `a_tier2_approval_on_the_resume_arms_the_gate_and_a_refusal_does_not`,
  `a_tier2_approval_on_a_reply_arms_the_gate_and_answers_no_ask`; `verify_loop`'s
  `a_resume_prompt_names_the_tier2_operation_the_commander_allowed`).
- The held-open `tool_call` of ADR-0006's sketch is still unowned, and it is now less necessary: the
  bridge's refusal is still per turn, but the decision is no longer lost. If that seam is ever built,
  the grant is the fallback it would have to stay consistent with.
- Two limits are deliberate. An approval that is never spent expires with the process (nothing
  persists it across a daemon restart), and a grant is spent by the *first* gate check that matches
  it — the Worker does not check that the calling session is the one the card named, because the
  approval is for the ticket's operation. Both are the same choice: a Tier 2 approval is a statement
  about an operation, not about a process.
- The command normal form is used for the pattern match as well as the key, and on both sides of
  the gate: `local_ipc::Tier2Policy::evaluate` matches patterns against it
  (`every_spelling_of_a_high_risk_command_gates_and_opens_a_card`) and the bridge's front door
  matches them against it too (`a whitespace or quoting variant of a Tier 2 command is still gated`,
  `a re-spelled Tier 2 command asks the gate, which opens the card`). That closes a pre-existing gap
  in full: `git  push` (two spaces), `git\tpush`, `git \ push` and `git "push"` previously matched
  no approval pattern anywhere and ran outright. The widen-the-match direction of dropping quoting
  means a quoted `'rm -rf /'` inside an `echo` is gated too — over-asking the Commander at worst,
  and a benign command (`cargo test`, `git status`) still runs ungated.

## Recorded, not fixed here

- **Ticket identity is `ticket_id` alone.** `panel_hub::web_api::TicketScheduler::rows_of` spans
  briefs and the event handlers pick the row that can take the transition, so a late report for a
  duplicate ticket id in another live brief can land the wrong `MergingIntegration` row with this
  ticket's commit sha. The clean fix is a `brief_id` on the Stage 3 status events, an M1 protocol
  change with its own schema regeneration and Hub ingest work; it is deferred as such rather than
  guessed at here.
- **The one-shot ledger inherits that identity.** `Tier2Approvals` keys a grant by
  `(ticket_id, tool|normalized command)` and nothing else, because neither the gate check
  (`Tier2GateCheckRequest`) nor the approval (`Tier2ApprovalTarget`) carries a `brief_id` today — the
  bridge does not have one in `PANEL_*` to send. So two live briefs that both declare `T1` in one
  Worker process share grant identity: an approval for brief A's `T1` is spendable by brief B's `T1`
  issuing the identical command. Same family, same fix (a `brief_id` on the protocol types), and it
  needs two concurrent briefs *plus* identical ticket ids *plus* identical commands to reach. Recorded
  rather than guessed at, like the row above.
- **These repair commits change more than tickets 15-19 own.** The escalation and landing paths run
  through `panel-hub` (`web_api.rs`, `db.rs`, `worker_gateway.rs`), `panel-worker` (`daemon.rs`,
  `verify_loop.rs`, `local_ipc.rs`) and `panel-protocol` (`domain.rs`, `wire.rs`, `ipc.rs`), none of
  which is inside tickets 15-19's `owned_paths`. Each change is load-bearing for those tickets'
  acceptance criteria and is recorded in an ADR (this one, 0006, 0007, 0008), so there is nothing to
  roll back — but the ticket files under `.scratch/panel-web/issues/` no longer describe the change
  surface, and the next reviewer should read this paragraph instead of re-deriving it.
