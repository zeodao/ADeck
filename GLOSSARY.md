# Domain Glossary (`GLOSSARY.md`)

> **Scope**: Canonical domain vocabulary for the **Multi-Agent Control Plane** (`panel`).  
> **Rule**: All specs, tickets, code symbols, database tables, and UI labels MUST use these exact terms and meanings. Do not invent synonyms (e.g., do not use "Task" for `TicketSpec`, "Master" for `panel-hub`, or "Runner" for `panel-worker`).

---

## 1. System Topology & Actors

| Term | Canonical Code / Wire Symbol | Definition |
| :--- | :--- | :--- |
| **Commander (Human-on-the-Loop)** | `User` / `Admin` | The human developer operating multiple AI coding agents across projects via `panel-web`, focusing exclusively on high-leverage decisions rather than terminal babysitting. |
| **Control Plane Contract Crate** | `panel-protocol` (M1) | The zero-I/O Rust crate serving as the single source of truth for state machines, domain payloads, wire envelopes, DAG/report validators, JSON Schemas, and exported TypeScript `.d.ts` definitions. |
| **External Control Hub** | `panel-hub` (M2) | The internet-accessible Rust + Axum + SQLite WAL control server that persists workflow state, ranks the Attention Inbox, enforces blind MCP calls, and coordinates Workers over 25-second HTTPS Long-Polling. |
| **External Solution MCP Server** | `solution-mcp` (M3) | The Bearer-Token-protected external MCP server that invokes high-compute reasoning backends (primarily the Antigravity Python SDK Runner) to generate an independent `McpProposal` from sanitized facts. |
| **Work PC Daemon** | `panel-worker` (M4) | The single-binary Rust daemon running on the developer's Linux/WSL workstation. It only makes outbound HTTPS connections to `panel-hub`, enforces three-layer deterministic sanitization, manages Git worktrees, and drives local coding agents. |
| **Decision Web Console** | `panel-web` (M5) | The TypeScript B/S frontend designed for low cognitive load: presenting the prioritized Attention Inbox, Stage 2 Spec Studio, Stage 3 Ticket DAG Board, Stage 4 Acceptance View, and Agent Fleet Monitor. |
| **L2 Managed Agent Driver** | `AgentDriver` / `PiDriver` (M6-L2) | The Rust driver embedded in `panel-worker` that spawns and controls managed coding agent sessions (starting with `pi --mode rpc`) via `stdin/stdout` JSONL, acting as the sole authoritative source for managed session lifecycle events. |
| **L1 Agent Bridge Extension** | `pi-panel-bridge` (M6-L1) | The TypeScript extension loaded inside `pi`. In managed sessions, it injects structured control-plane tools (`submit_stage2_explore`, `submit_stage2_compare`, `ask_human_decision`, `git_ro_query`) with in-turn validation and blocks Tier 2 / out-of-bounds `tool_call` operations. In unmanaged terminal sessions, it reports lifecycle heartbeats. |
| **Managed Agent Session** | `ManagedAgentSession` | An agent process spawned by `panel-worker` with `PANEL_SESSION_ID` injected, constrained to a specific role profile (`Stage2ReadOnly` or `Stage3Ticket`) and isolated inside a dedicated Git worktree. |
| **Unmanaged Agent Session** | `UnmanagedAgentSession` | An interactive `pi` session started manually by the developer in a terminal (without `PANEL_SESSION_ID`), passively observed by `pi-panel-bridge` and displayed in the Fleet Monitor. |

---

## 2. Four-Stage Workflow & State Machines

| Term | Canonical Code / Wire Symbol | Definition |
| :--- | :--- | :--- |
| **Workflow Stage** | `WorkflowStage` | The four macro phases of a requirement lifecycle: `Discuss` (Stage 1) → `Specify` (Stage 2) → `Implement` (Stage 3) → `Accept` (Stage 4). |
| **Stage 1: Discuss** | `WorkflowStage::Discuss` | The initial alignment stage where the user defines a `RequirementBrief` in `panel-web` assisted by pre-synced `RepoBaselineFacts`. |
| **Stage 2: Specify** | `WorkflowStage::Specify` | The architecture and planning stage governed by `Stage2SubState`: read-only repo exploration, blind external solution generation, evidence-based comparison & synthesis, and executable `TicketDAGDraft` decomposition. |
| **Stage 2 Sub-State** | `Stage2SubState` | The state machine inside Stage 2: `WorkerExploring` → `McpSolving` (skipped if `fast_track == true`) → `WorkerComparing` → `WaitDecision` → `SpecFrozen` (or `FailedDegraded` on external MCP failure). |
| **Fast-Track Mode** | `fast_track: bool` | An opt-in flag on `RequirementBrief` for small/straightforward changes that skips external `solution-mcp` dual-proposal generation and produces a single-proposal `ComparisonReport` + `TicketDAGDraft` directly during Stage 2.1. |
| **Proposal Round** | `proposal_round: u32` | A 1-based monotonic counter for Stage 2 iterations on a given `RequirementBrief`. Incrementing the round automatically marks any open `AttentionCard` from prior rounds as `Superseded`. |
| **Stage 3: Implement** | `WorkflowStage::Implement` | The concurrent execution stage where unlocked tickets from the frozen `TicketDAGDraft` execute in isolated Git worktrees and pass Two-Phase Verification (`Phase A` + `Phase B`) into the Integration Branch. |
| **Stage 4: Accept** | `WorkflowStage::Accept` | The final sign-off stage where the human reviews the sanitized `AcceptanceBundle` (file diff stats, public contract signature diffs, and verification evidence) and triggers local merge or tag archival. |

---

## 3. Stage 1 & Stage 2 Artifacts

| Term | Canonical Code / Wire Symbol | Definition |
| :--- | :--- | :--- |
| **Repo Baseline Facts** | `RepoBaselineFacts` | Project-level sanitized metadata scanned when a repo is bound or `HEAD` advances: `head_commit_sha`, `tech_stack`, `<REPO_ROOT>`-normalized `module_topology`, and `build_and_test_cmds`. |
| **Requirement Brief** | `RequirementBrief` | The frozen Stage 1 output specifying the user's goal, target modules, constraints, and `fast_track` mode. |
| **Sanitized Repo Facts** | `SanitizedRepoFacts` | Requirement-specific objective facts (`<= 24 KB`) extracted by the Worker during Stage 2.1 before proposing a solution: `public_contracts` (type/trait signatures only, zero implementation bodies) and `constraints_and_debt`. |
| **Proposal Body** | `ProposalBody` | The homogeneous schema shared by `WorkerProposal`, `McpProposal`, and `SynthesizedProposal`, containing `understanding`, `architecture_changes`, `interface_and_data_flow`, `ux_or_interaction_design`, explicit `assumptions`, `risks_and_mitigations`, and `estimated_scope`. |
| **Worker Proposal** | `WorkerProposal` | The initial technical proposal authored by the Worker's read-only `pi` agent in Stage 2.1 with full access to local source code. Strictly isolated from `solution-mcp`. |
| **Blind MCP Proposal** | `McpProposal` | The independent technical proposal generated by `solution-mcp` in Stage 2.2 using only `RequirementBrief` + `SanitizedRepoFacts`, with every unverified premise explicitly tagged as `inferred` in `assumptions`. |
| **Reality Check** | `RealityCheckItem` | A verification record in Stage 2.3 where the Worker checks an `McpProposal` assumption against actual source code and assigns a verdict (`Verified`, `Conflict`, `Infeasible`, or `MissingDep`) with a `<REPO_ROOT>/...` code reference. |
| **Steelman Strengths** | `mcp_steelman_strengths` | Mandatory section in `ComparisonReport` where the Worker must articulate 1–3 genuine strengths of `McpProposal` before critiquing it, preventing confirmation bias. |
| **Evidence-Based Rejection** | `rejected_from_mcp` | An entry in `ComparisonReport` rejecting an `McpProposal` idea; invariant-checked to require a non-empty `<REPO_ROOT>/path:line` `code_reference` proving conflict with actual repository constraints. |
| **Synthesized Proposal** | `SynthesizedProposal` | The unified architecture design in `ComparisonReport` combining the Worker's code-accurate foundation with adopted high-value designs from `McpProposal`. |
| **Ticket DAG Draft** | `TicketDAGDraft` | The executable directed acyclic graph of tickets (`TicketDraftItem`) produced alongside `SynthesizedProposal`, specifying `depends_on`, `owned_paths`, `shared_readonly_paths`, `verify_cmds`, and `acceptance_criteria`. |
| **Comparison Report** | `ComparisonReport` | The complete Stage 2 decision package submitted by the Worker (`reality_checks`, `mcp_steelman_strengths`, `adopted_from_mcp`, `rejected_from_mcp`, `synthesized_proposal`, `execution_plan: TicketDAGDraft`, and `open_questions`). |

---

## 4. Stage 3 & Stage 4 Execution Concepts

| Term | Canonical Code / Wire Symbol | Definition |
| :--- | :--- | :--- |
| **Ticket Spec** | `TicketSpec` | An instantiated, frozen Stage 3 work item derived from `TicketDAGDraft` after human approval (`SpecFrozen`). |
| **Ticket Status** | `TicketStatus` | The lifecycle state of a Stage 3 ticket: `Pending` → `Ready` → `Running` → `VerifyingTicket` (Phase A) → `MergingIntegration` (Phase B) → `Succeeded` (or `Blocked` / `Failed`). |
| **Escalation Resume** | `HubCommand::DispatchTicket` (re-sent) | The Hub's answer to an answered escalation. Resolving a card bound to a `Blocked` ticket takes the Hub's own `Blocked → Running` edge and re-dispatches the ticket in the same gesture (`TicketScheduler::dispatch_resumes`), because the asking session may already have ended: a `Tier2ApprovalGate` registers no waiter at all, and `/ipc/v1/human/ask` gives up as `superseded` on timeout. A live session is left alone (its answer travels as `DecisionReply` through its `HumanAskIdentity`); a session that ended is replaced by a fresh one, which receives the Commander's answer in the directive (`DispatchTicketCommand::resume`: `chosen_option_id`, `open_question_answers`, `note`) and starts its prompt from it — `panel_worker::verify_loop::stage3_resume_prompt` — instead of re-asking the question it just had answered, then reports `Ready → Running → … → Succeeded` from the top. The report an abandoned session had already emitted is coalesced through the legal edges, so a landed ticket unlocks its dependents instead of stalling the requirement (`docs/adr/0006-…`). |
| **Owned Paths** | `owned_paths: Vec<String>` | Glob patterns defining the exclusive file modification boundary of a ticket. Enforced synchronously by L1 `pi-panel-bridge` (`tool_call` hook) and verified by M4 Phase A `git diff --name-only`. |
| **Read-Only Snapshot Worktree** | `Stage2ReadOnlyWorktree` | A detached, `chmod -R a-w` read-only Git worktree (`~/.panel/worktrees/<project_id>/stage2-ro-r<round>`) used during Stage 2 so exploration never races with the developer's active working tree. |
| **Integration Branch** | `panel/<brief_id>/integration` | The requirement-dedicated Git branch into which all Stage 3 ticket worktrees merge serially under `IntegrationMergeLock`. |
| **Phase A Verification** | `VerifyingTicket` / `PhaseA` | Ticket-local self-check inside the ticket's own worktree: validates `owned_paths` boundary compliance and runs `ticket.verify_cmds`, feeding sanitized failure logs back to `pi` for up to `max_verify_retries` auto-repairs. |
| **Phase B Verification** | `MergingIntegration` / `PhaseB` | Integration-branch merge check under `IntegrationMergeLock`: rebases/merges the ticket into `panel/<brief_id>/integration` and re-runs `ticket.verify_cmds`. Merge conflicts or semantic breakage are fed back to `pi` to self-heal before advancing the integration branch pointer. |
| **Acceptance Bundle** | `AcceptanceBundle` | The sanitized Stage 4 sign-off package containing `git diff --stat` file summaries, public contract signature diffs (`ContractDiffSummary`), and all ticket + global verification command results (`VerifyReport`). |
| **Expected Ticket Set** | `expected/<ticket_id>` | The Worker's durable record of the tickets one requirement must land, written under `~/.panel/worktrees/<project_id>/<brief_id>/expected/` when the Hub dispatches each `DispatchTicket`. Stage 4 is offered by the Worker when every expected ticket has landed, so the set survives a restart and a requirement that still owes a ticket is never signed off (`docs/adr/0007-…`). The one writer outside dispatch is the end-to-end suite (`tests/e2e`), which records the frozen graph's tickets up front so the offer it asserts is made against a complete requirement; the record format is identical, and `docs/adr/0007-…`'s Addendum explains why the marker must not be armed by a partial set. |
| **Landed Ticket Ledger** | `tickets/<ticket_id>.json` | The Worker's durable `TicketVerification` record per landed ticket (integration commit, Phase A/Phase B reports, repair count), written the moment Phase B moves the integration pointer. It is what lets a restarted process reconstruct Stage 3/4 progress without the in-memory map. |
| **Stage 4 Offer** | `stage4-offered` | The Worker's durable marker that one requirement's `AcceptanceBundle` was already built and queued, written under `~/.panel/worktrees/<project_id>/<brief_id>/` beside the ledgers (never inside `expected/`, whose file names are ticket ids) and cleared only by a deliberate re-run. It is what stops a daemon reboot from re-running the brief's `global_acceptance_cmds` and re-delivering an offer the Hub has already applied; the Hub absorbs a duplicate anyway (`docs/adr/0007-…`). |

---

## 5. Attention, Security & Communication

| Term | Canonical Code / Wire Symbol | Definition |
| :--- | :--- | :--- |
| **Attention Inbox** | `AttentionInbox` | The default landing view of `panel-web` displaying open `AttentionCard` items sorted descending by dynamic `priority_score`: an *additive weighted sum* of the transitive `N_downstream` the card unblocks, the card's stage weight, its quick-win speed, its business priority, and a **saturating** wait-age term (`docs/adr/0005-…`). The score is recomputed per request and never cached as an ordering. |
| **Attention Card** | `AttentionCard` | A structured human decision request (`Stage2SpecGate`, `Stage3BlockedQuestion`, `Tier2ApprovalGate`, `Stage4SignOff`, or `DegradedRecovery`) with lifecycle `Open` → `Resolved` or `Superseded`. |
| **Quick Batch** | `QuickBatch` | An automatic grouping of homogeneous `Tier 1` binary/enum `AttentionCard` items sharing a `batch_group_id` for single-click batch approval. |
| **Three-Layer Deterministic Sanitizer** | `Sanitizer` | The outbound security gateway in `panel-worker` enforcing: **L1** credential/high-entropy token blocking, **L2** `<REPO_ROOT>`/`<HOME>` path normalization & private IP/hostname blocking, and **L3** blocking of `>15` contiguous lines of implementation code (control flow plus the `?`, `let mut ` and `const ` statement markers, inside `{...}`) while permitting pure type/trait contract signatures. |
| **In-Turn Self-Repair** | `InTurnValidation` | The synchronous loop where L1 `pi-panel-bridge` posts Stage 2 submissions to Worker `local_ipc`, receives `422 Unprocessable Entity` on Schema or `Sanitizer` violations, and returns `isError: true` to `pi` so the model fixes violations within the same conversation turn. |
| **Reconcile Snapshot** | `ReconcileSnapshot` | The state payload sent by `panel-worker` upon startup or reconnect so `panel-hub` can align active sessions, abort orphans, and re-queue lost commands without duplicate execution. The Hub's answer (`ReconcileDirective`) also reports its own `last_ack_seq_id` and the events it still owes an effect (`replayed_seq_ids`). |
| **Agent Ask Identity** | `HumanAskIdentity { session_id, ask_id: Option<String> }` | The pair that addresses a `DecisionReply` to the `/ipc/v1/human/ask` that is waiting (`docs/adr/0006-…`). A `Stage3BlockedQuestion` card carries both halves (`ask_id: Some("ask-000007")`) because the id is unique only inside the Worker process; a question from a Worker built before `ask_id` existed carries `session_id` with `ask_id: None`, which resolves to that session's oldest open ask — and matches nothing at all once that session has ended, which is why a timed-out `/ipc/v1/human/ask` is finished by an Escalation Resume rather than by this identity. A `Tier2ApprovalGate` is not delivered this way at all: it registers no waiter, so the Hub sends no `DecisionReply` for it and the resume carries the approval instead (`Tier 2 Approval Grant`). It travels to the Hub on `HumanDecisionRequestedEvent` (whose `ask_id` is `#[serde(default)]` for pre-upgrade Workers), is stored on the card as `AttentionCard::answer_to`, and is echoed verbatim on `AttentionResolution::answer_to` — the Hub is a courier and never invents one. |
| **Tier 2 Approval Grant** | `Tier2ApprovalTarget { ticket_id, tool_name, target }` / `Tier2Approvals` | The Commander's **allow** for one high-risk operation, carried on the `Tier2ApprovalGate` card as `AttentionCard::tier2_approval`, echoed onto `AttentionResolution::tier2_approval` **only when the option chosen was the approval** (a refusal carries `None`), and spent by `panel-worker::local_ipc::Tier2Policy::evaluate` exactly once for that ticket and that command. It exists because a Tier 2 gate blocks a `tool_call` and answers synchronously — nothing is waiting on the Worker side — so the approval reaches the ticket on the Escalation Resume and the resumed session's identical command is the one it lets through; every other command, and the same command a second time, still gates (`docs/adr/0009-…`). |
| **Applied-Event Ledger** | `worker_event_log` | `panel-hub`'s durable record of every ingested `WorkerEventEnvelope`: written in the *same* transaction as the batch acknowledgement, closed only once the event's state-machine effect has committed, and replayed by the Hub after every batch, on reconcile, and at boot. It is what makes "acked" mean "applied, or owed" (`docs/adr/0001-…`). |
