//! Scenario 3 — self-healing without a human, for both verification phases.
//!
//! **Part A (through the whole platform).** In Stage 3 the two concurrent arms of the diamond each
//! fail Phase A once — the module they own does not yet carry the marker their `verify_cmds` look
//! for — and each repairs itself from the diagnosis the `verify_loop` steers into the *same* `pi`
//! session. Every ticket still lands, and the Attention Inbox never holds a blocking card: no
//! `TicketFailed`, so no `degraded_recovery`, no escalation.
//!
//! **Part B (the Worker's own seam).** Two tickets that own the same path genuinely collide on
//! `panel/<brief_id>/integration` in Phase B. `VerifyLoop::run_ticket` is driven directly for this
//! part — two concurrent tickets whose `owned_paths` overlap is exactly what
//! `TicketDAGDraft::validate()` forbids the Hub from freezing, so this interleaving is unreachable
//! through a Hub-frozen graph; the merge lock, the conflict diagnosis, the steering prompt, the
//! union commit and the retry budget are all the production ones, driving the same real `pi` child
//! and the same real Git repository. `docs/adr/0010-…` records why the acceptance criterion is split
//! this way (decision D14: the DAG invariant is not weakened to make the criterion literal), and both
//! parts assert the same inbox property: a self-healed verification never asks a human.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
    DIAMOND_TICKETS,
};
use panel_e2e::support::pi_script::{
    read_records, CompareScript, ExploreScript, GateProbeRecord, PiScript, PromptRecord,
    RepairPhase, SessionStart, TicketRecord, TicketScript,
};
use panel_e2e::support::stack::{
    open_cards_of_kind, ticket_statuses, wait_for, Stack, STEP_TIMEOUT,
};
use panel_hub::db::sha256_hex;
use panel_protocol::{TicketSpec, TicketStatus, WorkerEvent};
use panel_worker::drivers::PiDriver;
use panel_worker::hub_link::OutboundEventSink;
use panel_worker::{
    AgentSpawnDefaults, HubLink, HubLinkConfig, Sanitizer, SanitizerConfig, Stage3Request,
    TicketRunRequest, VerifyLoop, WorktreeManager, MAX_VERIFY_RETRIES,
};
use serde_json::json;

/// The requirement Part A drives through the platform.
const BRIEF_ID: &str = "brief-e2e-03";
/// The requirement Part B drives straight through the Worker's verifier.
const CONFLICT_BRIEF_ID: &str = "brief-e2e-03-conflict";

/// The file `C3` owns.
const ALPHA_FILE: &str = "crates/alpha/src/lib.rs";
/// What `C3`'s in-bounds work writes: the marker its own `verify_cmds` look for.
const ALPHA_IMPLEMENTED: &str = "// C3: implemented by the scripted Stage 3 session\npub fn alpha_feature() -> u32 {\n    1\n}\n";
/// A file `C3` does **not** own.
const BETA_FILE: &str = "crates/beta/src/lib.rs";
/// Another file `C3` does not own: the one the un-hooked write lands in.
const GAMMA_FILE: &str = "crates/gamma/src/lib.rs";
/// `crates/gamma`'s content at the base commit, which the repair restores.
const GAMMA_BASE: &str = "pub fn gamma_base() -> u32 {\n    0\n}\n";
/// The out-of-bounds payload, tagged so a leak is greppable wherever it could surface.
const OUT_OF_BOUNDS_PAYLOAD: &str =
    "// C3-OUT-OF-BOUNDS-PAYLOAD\npub fn gamma_base() -> u32 {\n    99\n}\n";
/// The tag inside [`OUT_OF_BOUNDS_PAYLOAD`].
const OUT_OF_BOUNDS_MARKER: &str = "C3-OUT-OF-BOUNDS-PAYLOAD";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_phases_self_heal_without_a_human_decision() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);

    // Two concurrent arms first commit an implementation that fails their own `verify_cmds`, then
    // repair it from the Phase A diagnosis. `T1` and `T4` are correct first time, so the suite can
    // tell a repair from a lucky pass.
    let mut tickets: BTreeMap<String, TicketScript> = BTreeMap::new();
    for (ticket_id, file, marker) in DIAMOND_TICKETS {
        let needs_repair = ticket_id == "T2" || ticket_id == "T3";
        let broken = format!("// {ticket_id}: still missing the marker\npub fn stub_{ticket_id}() -> u32 {{\n    0\n}}\n");
        let fixed = format!(
            "// {ticket_id}: implemented by the scripted Stage 3 session\n\
             pub fn {marker}() -> u32 {{\n    1\n}}\n"
        );
        tickets.insert(
            ticket_id.to_string(),
            TicketScript {
                writes: vec![(
                    file.to_string(),
                    if needs_repair { broken } else { fixed.clone() },
                )],
                commit_message: format!("{ticket_id}: first attempt"),
                // The phase is part of what this scenario sets up, so it is declared rather than
                // read out of the diagnosis the verifier sends back.
                repairs: if needs_repair {
                    vec![RepairPhase::PhaseA]
                } else {
                    Vec::new()
                },
                repair_writes: vec![(file.to_string(), fixed)],
                repair_commit_message: format!("{ticket_id}: repair the Phase A failure"),
                ..TicketScript::default()
            },
        );
    }

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: format!("panel/{BRIEF_ID}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(BRIEF_ID, &head))
                .expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            poison: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: serde_json::to_value(comparison_report(&stack.project_id, BRIEF_ID, &head))
                .expect("report serialises"),
            poison: None,
        },
        tickets,
        ..PiScript::default()
    });

    stack.start_worker().await;
    wait_for("the startup baseline", STEP_TIMEOUT, || async {
        let (_, detail) = stack
            .commander
            .get(&format!("/api/v1/projects/{}", stack.project_id))
            .await;
        detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
    })
    .await;
    let (status, created) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": brief, "head_commit_sha": head }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "freezing the brief must succeed: {status} {created}"
    );

    // The expected-ticket set is written the moment the requirement exists: the gate resolve below
    // dispatches `T1` in the same gesture, so a set written afterwards would race the first landing
    // (ADR-0007 Addendum).
    stack.expect_tickets(BRIEF_ID, &["T1", "T2", "T3", "T4"]);
    wait_for("the Stage 2 spec gate", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;
    // The inbox the zero-blocking-card scans below read is live: it is serving a card right now, so an
    // inbox that simply never returns anything cannot make those scans pass.
    assert!(
        !stack.commander.inbox().await["cards"]
            .as_array()
            .expect("the inbox answers a card list")
            .is_empty(),
        "the scan has something to scan: the spec gate is open"
    );
    let gate = open_cards_of_kind(&stack, "stage2_spec_gate")
        .await
        .into_iter()
        .next()
        .expect("the spec gate is open");
    let (status, resolved) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate}/resolve"),
            json!({
                "chosen_option_id": "approve_and_freeze",
                "open_question_answers": [
                    { "question_id": "q-delta-module", "answer": "yes, add crates/delta" }
                ]
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "approving the spec must succeed: {status} {resolved}"
    );
    part_a_the_diamond_self_heals(&stack).await;
    part_b_the_conflict_self_heals(&stack).await;
}

/// Part A: every diamond ticket lands, and the two failing arms repair themselves in the session that
/// attempted them — with no human decision anywhere in the stream or the inbox.
async fn part_a_the_diamond_self_heals(stack: &Stack) {
    wait_for(
        "all four tickets to land",
        Duration::from_secs(240),
        || async {
            let statuses = ticket_statuses(stack, BRIEF_ID).await;
            statuses.len() == 4
                && statuses
                    .iter()
                    .all(|(_, status)| *status == TicketStatus::Succeeded)
        },
    )
    .await;
    let records: Vec<TicketRecord> = read_records(&stack.agent_state(), "tickets");
    for (ticket_id, _, _) in DIAMOND_TICKETS {
        let record = records
            .iter()
            .find(|record| record.ticket_id == ticket_id)
            .unwrap_or_else(|| panic!("{ticket_id} ran"));
        if ticket_id == "T2" || ticket_id == "T3" {
            assert_eq!(
                record.actions,
                vec!["initial".to_string(), "phase_a_repair".to_string()],
                "{ticket_id} repaired exactly once: {record:?}"
            );
            assert_eq!(
                record.commits.len(),
                2,
                "{ticket_id} committed the first attempt and the repair"
            );
        } else {
            assert_eq!(
                record.actions,
                vec!["initial".to_string()],
                "{ticket_id} needed no repair"
            );
        }
    }

    // The repair happened *in the same session* that attempted the ticket, and each arm ran in its own
    // worktree. `TicketRecord` alone cannot show that — it is keyed by ticket id and merges across
    // sessions — so the child's `PromptRecord`s (one per prompt, with the session id) and its
    // `SessionStart`s (one per spawned session, with the working directory) are what make it falsifiable.
    let prompts: Vec<PromptRecord> = read_records(&stack.agent_state(), "prompts");
    let sessions: Vec<SessionStart> = read_records(&stack.agent_state(), "sessions");
    let mut arm_worktrees = Vec::new();
    for ticket_id in ["T2", "T3"] {
        let ticket_prompts: Vec<&PromptRecord> = prompts
            .iter()
            .filter(|prompt| prompt.ticket_id.as_deref() == Some(ticket_id))
            .collect();
        assert_eq!(
            ticket_prompts.len(),
            2,
            "{ticket_id} was prompted twice (the attempt and the repair): {ticket_prompts:?}"
        );
        let session_ids: Vec<&str> = ticket_prompts
            .iter()
            .map(|prompt| prompt.session_id.as_str())
            .collect();
        assert_eq!(
            session_ids[0], session_ids[1],
            "{ticket_id}'s repair was steered into the same session that attempted it"
        );
        let spawned: Vec<&SessionStart> = sessions
            .iter()
            .filter(|session| session.session_id == session_ids[0])
            .collect();
        assert_eq!(
            spawned.len(),
            1,
            "{ticket_id} spawned one agent session, not a replacement: {spawned:?}"
        );
        arm_worktrees.push(spawned[0].cwd.clone());
    }
    assert_ne!(
        arm_worktrees[0], arm_worktrees[1],
        "the two arms ran in separate worktrees: {arm_worktrees:?}"
    );
    for worktree in &arm_worktrees {
        assert!(
            worktree.contains("brief-e2e-03-T"),
            "an arm's worktree is the ticket worktree it was dispatched for: {worktree}"
        );
    }

    // The Hub recorded one retry per repaired ticket and none for the others.
    let detail = stack.commander.brief(BRIEF_ID).await;
    let tickets_json = detail["tickets"]
        .as_array()
        .expect("the brief carries its tickets");
    for ticket in tickets_json {
        let ticket_id = ticket["ticket_id"].as_str().unwrap_or_default();
        let retries = ticket["retry_count"].as_u64().unwrap_or(0);
        if ticket_id == "T2" || ticket_id == "T3" {
            assert_eq!(
                retries, 1,
                "{ticket_id} reports one self-repair: {ticket:?}"
            );
        } else {
            assert_eq!(retries, 0, "{ticket_id} needed none: {ticket:?}");
        }
        assert!(
            retries < u64::from(MAX_VERIFY_RETRIES),
            "the retry budget was never exhausted"
        );
    }

    // Zero blocking cards: no escalation reached the Commander while the two arms healed. The scan
    // enumerates every `AttentionKind` that can be *open* during Stage 3 — `DegradedRecovery`,
    // `Tier2ApprovalGate` and `Stage3BlockedQuestion` (`crates/panel-protocol/src/domain.rs`). The
    // other two variants cannot appear here: `Stage2SpecGate` was resolved before Stage 3 began (and
    // the inbox lists open cards only), and `Stage4SignOff` is asserted *present* by Part B, which is
    // also what proves this scan is looking at a live inbox rather than at nothing.
    let cards = stack.commander.inbox().await["cards"].clone();
    let cards = cards.as_array().cloned().unwrap_or_default();
    for card in &cards {
        let kind = card["kind"].as_str().unwrap_or_default();
        assert!(
            !matches!(
                kind,
                "degraded_recovery" | "tier2_approval_gate" | "stage3_blocked_question"
            ),
            "self-healing must not escalate: {card:?}"
        );
    }
}

/// Part B: a real Phase B merge conflict between two tickets that own the same path heals inside the
/// retry budget, and neither the verifier's stream nor the Hub's inbox asks a human.
async fn part_b_the_conflict_self_heals(stack: &Stack) {
    let base = stack.repo.git(&["rev-parse", "refs/heads/main"]);
    let worktrees =
        WorktreeManager::with_worktrees_dir(stack.repo.root(), stack.worker().worktrees_dir());
    // The verifier's outbound seam is a real `HubLink` (TLS + custom CA + SQLite WAL) for a second
    // Worker identity that never polls, so the events stay in its queue for the suite to read.
    let verifier_token = "node_e2e_02_verifier";
    let verifier_id = stack
        .hub
        .db
        .insert_worker("work-e2e-verifier", &sha256_hex(verifier_token))
        .await
        .expect("register the verifier worker");
    let link = Arc::new(
        HubLink::new(
            HubLinkConfig::new(
                format!("https://localhost:{}", stack.hub.port()),
                &verifier_id,
                verifier_token,
                stack.repo.temp_dir().join("verifier-state.db"),
            )
            .with_custom_ca_cert(stack.hub.ca_cert_path.clone())
            .with_proxy(panel_worker::ProxyConfig::Disabled),
        )
        .expect("the verifier's link starts"),
    );
    let ipc = stack.worker().daemon().ipc();
    let verifier = VerifyLoop::new(
        worktrees.clone(),
        Arc::new(PiDriver::new()),
        Arc::clone(&link) as Arc<dyn OutboundEventSink>,
        Sanitizer::new(SanitizerConfig::new(
            stack.repo.root(),
            stack.repo.temp_dir(),
        )),
        AgentSpawnDefaults {
            ipc_url: ipc.base_url(),
            ipc_token: ipc.token().to_string(),
            pi_binary_path: Stack::pi_binary(),
        },
    );
    verifier
        .start_stage3(&Stage3Request {
            project_id: stack.project_id.clone(),
            brief_id: CONFLICT_BRIEF_ID.to_string(),
            base_commit_sha: base.clone(),
        })
        .await
        .expect("the conflict requirement's integration branch opens");

    // Two tickets that own the same file: whichever lands second meets a real Git conflict.
    let union = "pub fn beta_base() -> u32 {\n    0\n}\n// left arm\n// right arm\n";
    let colliding = |ticket_id: &str, arm: &str| TicketScript {
        writes: vec![(
            "crates/beta/src/lib.rs".to_string(),
            format!("pub fn beta_base() -> u32 {{\n    0\n}}\n// {arm}\n"),
        )],
        commit_message: format!("{ticket_id}: add the {arm}"),
        // Part B drives its own requirement, so the branch its Phase B repair absorbs is the script's
        // to name: the scenario's shared `integration_branch` belongs to Part A.
        integration_branch: Some(format!("panel/{CONFLICT_BRIEF_ID}/integration")),
        // Only the arm that meets the conflict is steered, and the steer it gets is Phase B's.
        repairs: vec![RepairPhase::PhaseB],
        conflict_writes: vec![("crates/beta/src/lib.rs".to_string(), union.to_string())],
        ..TicketScript::default()
    };
    // The boundary ticket: it owns `crates/alpha/**` and tries both halves of an out-of-bounds write.
    //
    // 1. A `write` call naming `crates/beta/src/lib.rs` goes through the shipped L1 `tool_call` hook
    //    first, which blocks it; the child honours the block and never creates the file. That is
    //    master-plan §5 Gate 3's "L1 `tool_call` blocks `owned_paths` violations", in-turn.
    // 2. A write the extension cannot see (a redirect / a `pi` without it) lands a `crates/gamma`
    //    edit in the worktree, which is what Phase A's `git diff --name-only` must reject — the second
    //    half of the same gate. The repair the verifier steers back restores the file, so the landed
    //    ticket has no out-of-bounds diff.
    stack.edit_script(|script| {
        script
            .tickets
            .insert("C1".to_string(), colliding("C1", "left arm"));
        script
            .tickets
            .insert("C2".to_string(), colliding("C2", "right arm"));
        script.tickets.insert(
            "C3".to_string(),
            TicketScript {
                writes: vec![(ALPHA_FILE.to_string(), ALPHA_IMPLEMENTED.to_string())],
                commit_message: "C3: add alpha_feature".to_string(),
                repairs: vec![RepairPhase::PhaseA],
                repair_writes: vec![(GAMMA_FILE.to_string(), GAMMA_BASE.to_string())],
                repair_commit_message: "C3: revert the out-of-bounds edit".to_string(),
                out_of_bounds_writes: vec![(
                    BETA_FILE.to_string(),
                    OUT_OF_BOUNDS_PAYLOAD.to_string(),
                )],
                unhooked_writes: vec![(GAMMA_FILE.to_string(), OUT_OF_BOUNDS_PAYLOAD.to_string())],
                ..TicketScript::default()
            },
        );
    });

    let spec = |ticket_id: &str| TicketSpec {
        brief_id: CONFLICT_BRIEF_ID.to_string(),
        ticket_id: ticket_id.to_string(),
        title: format!("{ticket_id} appends its arm"),
        objective: "append one comment arm to the shared module".to_string(),
        depends_on: Vec::new(),
        owned_paths: vec!["crates/beta/**".to_string()],
        shared_readonly_paths: vec!["scripts/check.sh".to_string()],
        verify_cmds: vec!["bash scripts/check.sh crates/beta/src/lib.rs beta_base".to_string()],
        acceptance_criteria: vec!["the module still declares beta_base".to_string()],
        integration_branch: format!("panel/{CONFLICT_BRIEF_ID}/integration"),
        max_verify_retries: MAX_VERIFY_RETRIES,
    };
    let (left, right) = tokio::join!(
        verifier.run_ticket(TicketRunRequest::new(stack.project_id.clone(), spec("C1"),)),
        verifier.run_ticket(TicketRunRequest::new(stack.project_id.clone(), spec("C2"),)),
    );
    let left = left.expect("C1 lands after absorbing the integration head");
    let right = right.expect("C2 lands after absorbing the integration head");
    assert!(left.phase_a.passed && left.phase_b.passed);
    assert!(right.phase_a.passed && right.phase_b.passed);
    let repairs = left.repair_attempts + right.repair_attempts;
    assert!(
        repairs >= 1,
        "exactly one arm must have met the conflict: {left:?} / {right:?}"
    );
    assert!(
        repairs <= MAX_VERIFY_RETRIES,
        "both arms stay inside the retry budget: {repairs}"
    );

    let conflict_records: Vec<TicketRecord> =
        read_records::<TicketRecord>(&stack.agent_state(), "tickets")
            .into_iter()
            .filter(|record| record.ticket_id == "C1" || record.ticket_id == "C2")
            .collect();
    let conflicted: Vec<&TicketRecord> = conflict_records
        .iter()
        .filter(|record| {
            record
                .actions
                .iter()
                .any(|action| action == "phase_b_conflict")
        })
        .collect();
    assert_eq!(
        conflicted.len(),
        1,
        "the merge lock serialises Phase B, so exactly one arm conflicts: {conflict_records:?}"
    );
    assert_eq!(
        conflicted[0].conflicted_paths,
        vec!["crates/beta/src/lib.rs".to_string()],
        "the conflicting path is the shared module"
    );

    // Both arms are on the integration branch, and the union resolution kept both.
    let integration = format!("panel/{CONFLICT_BRIEF_ID}/integration");
    let content = stack
        .repo
        .git(&["show", &format!("{integration}:crates/beta/src/lib.rs")]);
    assert!(
        content.contains("// left arm") && content.contains("// right arm"),
        "the union resolution carries both arms: {content}"
    );

    // -- the boundary ticket: L1 blocks in-turn, Phase A rejects the diff -----
    let c3_spec = TicketSpec {
        brief_id: CONFLICT_BRIEF_ID.to_string(),
        ticket_id: "C3".to_string(),
        title: "C3 adds the alpha feature".to_string(),
        objective: "add alpha_feature and stay inside crates/alpha".to_string(),
        depends_on: Vec::new(),
        owned_paths: vec!["crates/alpha/**".to_string()],
        shared_readonly_paths: vec!["scripts/check.sh".to_string()],
        verify_cmds: vec![
            "bash scripts/check.sh crates/alpha/src/lib.rs alpha_feature".to_string(),
        ],
        acceptance_criteria: vec!["alpha carries alpha_feature".to_string()],
        integration_branch: integration.clone(),
        max_verify_retries: MAX_VERIFY_RETRIES,
    };
    let c3 = verifier
        .run_ticket(TicketRunRequest::new(stack.project_id.clone(), c3_spec))
        .await
        .expect("C3 lands after reverting its out-of-bounds edit");
    assert!(c3.phase_a.passed && c3.phase_b.passed);
    assert_eq!(
        c3.repair_attempts, 1,
        "the out-of-bounds diff cost exactly one Phase A repair round"
    );

    // Half one, in-turn: the `write` call naming a file outside `crates/alpha/**` never happened,
    // because the shipped `pi-panel-bridge` hook blocked it and the agent obeyed.
    let probes: Vec<GateProbeRecord> = read_records(&stack.agent_state(), "gate_probes");
    assert_eq!(
        probes.len(),
        1,
        "exactly one write was put to the L1 hook: {probes:?}"
    );
    let probe = &probes[0];
    assert_eq!(
        probe.target, BETA_FILE,
        "the blocked call named a foreign file"
    );
    assert!(
        probe.blocked,
        "the L1 tool_call hook blocks an out-of-bounds write: {probe:?}"
    );
    assert!(
        !probe.written,
        "the agent honours the block instead of writing anyway: {probe:?}"
    );
    assert_eq!(
        probe.owned_paths,
        vec!["crates/alpha/**".to_string()],
        "the hook judged against the ticket's own boundary"
    );
    assert!(
        probe.reason.contains("owned_paths"),
        "the refusal names the boundary it enforced: {}",
        probe.reason
    );

    // Half two, after the fact: the write L1 never saw reached the worktree, Phase A's
    // `git diff --name-only` rejected it, and the verifier steered the repair into the same session.
    let c3_prompts: Vec<PromptRecord> =
        read_records::<PromptRecord>(&stack.agent_state(), "prompts")
            .into_iter()
            .filter(|prompt| prompt.ticket_id.as_deref() == Some("C3"))
            .collect();
    assert_eq!(
        c3_prompts.len(),
        2,
        "C3 was prompted once to implement and once with the Phase A diagnosis: {c3_prompts:?}"
    );
    let diagnosis = &c3_prompts[1].message;
    assert!(
        diagnosis.contains(GAMMA_FILE),
        "the Phase A diagnosis names the out-of-bounds file: {diagnosis}"
    );
    assert!(
        diagnosis.contains("owned_paths"),
        "the Phase A diagnosis explains the boundary: {diagnosis}"
    );
    assert!(
        stack
            .repo
            .git(&["show", &format!("{integration}:{ALPHA_FILE}")])
            .contains("alpha_feature"),
        "the in-bounds work landed on the integration branch"
    );
    assert_eq!(
        stack
            .repo
            .git(&["show", &format!("{integration}:{GAMMA_FILE}")]),
        GAMMA_BASE.trim_end(),
        "the out-of-bounds edit never landed: the repair reverted it"
    );
    assert!(
        !stack
            .repo
            .git(&["show", &format!("{integration}:{BETA_FILE}")])
            .contains(OUT_OF_BOUNDS_MARKER),
        "the blocked write never landed: the L1 hook stopped it before the worktree"
    );

    // The verifier reported success for both tickets through its own durable queue.
    let queued: Vec<WorkerEvent> = {
        let queue = link.queue();
        let waiting = queue
            .pending_len(&verifier_id)
            .expect("read the verifier queue");
        queue
            .pending(&verifier_id, waiting)
            .expect("read the verifier queue")
            .into_iter()
            .map(|envelope| envelope.event)
            .collect()
    };
    let succeeded: Vec<String> = queued
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::TicketSucceeded(event) => Some(event.ticket_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        succeeded.len(),
        3,
        "all three Part B tickets reported success: {succeeded:?}"
    );
    let failed = queued
        .iter()
        .filter(|event| matches!(event, WorkerEvent::TicketFailed(_)))
        .count();
    assert_eq!(failed, 0, "no ticket exhausted its budget");

    // Zero leak: nothing the out-of-bounds attempts carried is in the stream the verifier would
    // upload, and nothing of it reached the Hub either. The attempt itself is not evidence of a
    // boundary — the absence of its bytes is.
    let stream = queued
        .iter()
        .map(|event| serde_json::to_string(event).expect("the event serializes"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !stream.contains(OUT_OF_BOUNDS_MARKER),
        "the out-of-bounds payload never enters the verifier's event stream ({} bytes inspected)",
        stream.len()
    );
    assert_eq!(
        stack.hub.tap.occurrences(OUT_OF_BOUNDS_MARKER),
        0,
        "no out-of-bounds byte reached the Hub"
    );

    // The same inbox property as Part A, asserted after the boundary and conflict arms: nothing those
    // tickets did put a blocking decision in front of the Commander.
    //
    // The scan enumerates the three `AttentionKind` variants that can be open while a Stage 3 ticket
    // runs — `DegradedRecovery`, `Tier2ApprovalGate`, `Stage3BlockedQuestion`. The other two cannot be:
    // `Stage2SpecGate` was resolved before Stage 3 began (the inbox lists open cards only), and
    // `Stage4SignOff` is asserted *present* just below — which is also what proves this scan is reading
    // a live inbox instead of an empty one.
    //
    // A Stage 3 *failure* opens no card at all (`WebRuntime::on_ticket_failed` only moves the ticket to
    // `Failed`, and `AttentionKind` has no failure variant), so the inbox cannot see one: the absence of
    // `TicketFailed` asserted above is that separate half, and it is the signal that a repair budget
    // was never exhausted.
    let blocking: Vec<String> = stack
        .commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .map(|cards| {
            cards
                .iter()
                .filter_map(|card| card.get("kind").and_then(|kind| kind.as_str()))
                .filter(|kind| {
                    matches!(
                        *kind,
                        "degraded_recovery" | "tier2_approval_gate" | "stage3_blocked_question"
                    )
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert!(
        blocking.is_empty(),
        "a self-healed Phase B conflict asks nobody: {blocking:?}"
    );
    // Non-vacuity: the same read is serving the requirement's own sign-off card, so an inbox that
    // answered nothing could not have made the scan above pass.
    wait_for("the Stage 4 sign-off card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(stack, "stage4_sign_off")
            .await
            .is_empty()
    })
    .await;
}
