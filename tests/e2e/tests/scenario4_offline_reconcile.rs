//! Scenario 4 — network disconnect, offline WAL buffering, and reconcile recovery.
//!
//! The Worker's only outbound path is a severable TCP gate in front of the Hub's TLS listener. The
//! scripted Stage 2.1 session is held *mid-round* (it has opened the read-only snapshot and not yet
//! spoken), the path is cut, and only then does the session submit: the submission is validated
//! locally, the completion event is written to the Worker's offline SQLite WAL, and nothing leaves
//! the workstation.
//!
//! Restoring the path drives the real recovery: `POST /api/v1/worker/reconcile` first, then the
//! ordered replay of everything the WAL owes through `POST /api/v1/worker/events`. The scenario then
//! proves the two properties the ticket names — the buffered events arrive exactly once by
//! `(worker_id, seq_id)`, and no state transition is lost or duplicated — by replaying the captured
//! batch a second time and requiring the Hub to ignore every event in it.
//!
//! "No duplicate command" is asserted from **both ends**: the Hub hands a directive out exactly once
//! (`worker_gateway::deliver_pending` stamps `dispatched_at_ms`, so only reconcile makes it pending
//! again), and this suite's drive loop still refuses to execute a `cmd_id` it has already run
//! (deviation 1 of `tests/e2e/README.md`). So the scenario counts the Hub's own poll answers — the tap
//! buffers them — to show the directive was delivered exactly once, and then asserts the *effects* are
//! singular (one explore session, one submission, one completed event, one round), so neither half is
//! self-reported. Before the P0-5 fix the same wire count was `> 1`, because the Hub re-delivered every
//! unacked directive on each poll; the harness's executed-set is what absorbed it then, and it stays as
//! defence in depth.

use std::collections::BTreeMap;
use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, diamond_ticket_scripts, mcp_proposal, requirement_brief,
    sanitized_repo_facts, worker_proposal,
};
use panel_e2e::support::hub::WorkerClient;
use panel_e2e::support::pi_script::{
    read_records, CompareScript, ExploreScript, PiScript, SessionStart, SnapshotObservation,
    SubmissionRecord,
};
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use serde_json::json;

/// The requirement this scenario drives.
const BRIEF_ID: &str = "brief-e2e-04";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_severed_link_buffers_events_and_replays_them_exactly_once() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);
    let hold_marker = stack.repo.temp_dir().join("release-the-round");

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
            hold_until: Some(hold_marker.display().to_string()),
        },
        compare: CompareScript {
            report: serde_json::to_value(comparison_report(&stack.project_id, BRIEF_ID, &head))
                .expect("report serialises"),
            poison: None,
        },
        tickets: diamond_ticket_scripts(),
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
    let worker = stack.worker();
    assert_eq!(
        worker.journal_mode(),
        "wal",
        "the offline queue is a SQLite WAL database"
    );

    // -- the round opens, then the path is cut underneath it ---------------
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
    wait_for(
        "the Stage 2.1 session to open its snapshot",
        STEP_TIMEOUT,
        || async {
            !read_records::<SnapshotObservation>(&stack.agent_state(), "snapshots").is_empty()
        },
    )
    .await;

    let tap_before = stack.hub.tap.len();
    stack.gate.sever();
    assert!(stack.gate.is_severed());
    // Only now does the held round submit: the submission is validated locally and the completion
    // event is buffered, because there is nowhere to send it.
    std::fs::write(&hold_marker, b"go").expect("release the round");

    wait_for(
        "the completion event to be buffered locally",
        STEP_TIMEOUT,
        || async {
            stack
                .worker()
                .buffered_events()
                .iter()
                .any(|envelope| envelope.event.event_kind() == "stage2_explore_completed")
        },
    )
    .await;
    let buffered = stack.worker().buffered_events();
    assert!(
        !buffered.is_empty(),
        "a severed link keeps the event in the WAL instead of dropping it"
    );
    let lowest_buffered = buffered
        .iter()
        .map(|envelope| envelope.seq_id)
        .min()
        .expect("a buffered event");
    assert!(
        stack.worker().last_ack_seq_id() < lowest_buffered,
        "nothing buffered has been acknowledged while the path is down (ack {}, lowest buffered {})",
        stack.worker().last_ack_seq_id(),
        lowest_buffered
    );
    // Nothing reached the Hub while the path was down, and no state transition happened there.
    let after_sever = stack.hub.tap.records()[tap_before..].to_vec();
    assert!(
        after_sever
            .iter()
            .all(|record| !record.body.contains("stage2_explore_completed")),
        "no buffered event may reach the Hub while the path is severed"
    );
    let brief_before = stack.commander.brief(BRIEF_ID).await;
    assert_eq!(
        brief_before["brief"]["stage2_substate"], "worker_exploring",
        "the Hub cannot advance while it is unreachable: {brief_before}"
    );

    // -- reconnect: reconcile, then replay in order ------------------------
    let tap_before = stack.hub.tap.len();
    stack.gate.restore();
    wait_for(
        "the Hub to advance past exploration",
        STEP_TIMEOUT,
        || async {
            let brief = stack.commander.brief(BRIEF_ID).await;
            brief["brief"]["stage2_substate"] != json!("worker_exploring")
        },
    )
    .await;
    let after_restore = stack.hub.tap.records()[tap_before..].to_vec();
    let reconcile_at = after_restore
        .iter()
        .position(|record| record.path == "/api/v1/worker/reconcile")
        .expect("reconnecting starts with POST /api/v1/worker/reconcile");
    let replay_at = after_restore
        .iter()
        .position(|record| record.body.contains("stage2_explore_completed"))
        .expect("the buffered event is replayed through POST /api/v1/worker/events");
    assert!(
        reconcile_at < replay_at,
        "reconcile precedes the replay: {after_restore:?}"
    );

    let brief_reconnected = stack.commander.brief(BRIEF_ID).await;
    assert_eq!(
        brief_reconnected["round"]["has_worker_proposal"],
        json!(true),
        "the buffered proposal reached the Hub: {brief_reconnected}"
    );
    // Everything the outage buffered is retired: the Worker may already owe *newer* events (the
    // comparison round runs once the explore report lands), so the statement is about the buffered
    // set, not about an empty queue.
    let highest_buffered = buffered
        .iter()
        .map(|envelope| envelope.seq_id)
        .max()
        .expect("a buffered event");
    assert!(
        stack.worker().last_ack_seq_id() >= highest_buffered,
        "the Hub acknowledged the outage's buffered seq_ids (ack {}, buffered up to {highest_buffered})",
        stack.worker().last_ack_seq_id()
    );
    let still_buffered = stack.worker().buffered_events();
    assert!(
        still_buffered
            .iter()
            .all(|envelope| envelope.seq_id > highest_buffered),
        "no buffered seq_id survived the replay: {still_buffered:?}"
    );

    // Quiesce the Worker before the replay probe: with nothing else writing, "the duplicate changed
    // nothing" is a statement about the Hub's deduplication rather than about a race.
    if let Some(worker) = stack.worker.take() {
        worker.stop().await;
    }
    // Let the Hub finish applying whatever the last upload carried, so "before" and "after the
    // replay" are two quiescent observations.
    let db_path = stack.repo.temp_dir().join("panel-hub.sqlite3");
    let mut previous = hub_event_log(&db_path);
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let current = hub_event_log(&db_path);
        if current == previous {
            break;
        }
        previous = current;
    }
    let brief_after = stack.commander.brief(BRIEF_ID).await;

    // -- exactly once, and no lost or duplicated transition ---------------
    let ingested = hub_event_log(&db_path);
    let mut distinct = ingested.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(
        ingested.len(),
        distinct.len(),
        "each (worker_id, seq_id) is ingested once: {ingested:?}"
    );
    for envelope in &buffered {
        assert!(
            distinct.contains(&envelope.seq_id),
            "buffered seq {} was replayed: {distinct:?}",
            envelope.seq_id
        );
    }
    let uploads = stack.hub.tap.bodies_for("/api/v1/worker/events");
    let explored: usize = uploads
        .iter()
        .map(|body| body.matches("stage2_explore_completed").count())
        .sum();
    assert_eq!(
        explored, 1,
        "the round was reported exactly once: no lost transition, no second runner"
    );
    let failed: usize = uploads
        .iter()
        .map(|body| body.matches("stage2_failed").count())
        .sum();
    assert_eq!(failed, 0, "the outage must not look like a failed round");
    let round = stack.commander.brief(BRIEF_ID).await;
    assert_eq!(
        round["round"]["round"],
        json!(1),
        "the brief is still on its first Stage 2 round: {round}"
    );

    // -- the Hub handed the directive out exactly once, and it ran once ----------
    //
    // The first half is the Hub's own behaviour, read off the wire: a directive becomes *in flight* the
    // moment a poll returns it (`dispatched_at_ms`), and only reconcile — which this round never
    // needed — puts it back in the pending set. So an unacked directive appears in exactly one poll
    // answer. The count is what used to be `> 1` (the P0-5 redelivery defect, recorded as Finding 1 of
    // this suite's README): before the fix the same `DispatchExplore` was handed out on every poll for
    // the whole round, and a real `Daemon::execute` spawned a second `ExploreCompareRunner` on the same
    // `stage2-ro-r<n>` snapshot path.
    let deliveries = directive_deliveries(&stack);
    let explore: Vec<&usize> = deliveries
        .iter()
        .filter(|((kind, _), _)| kind == "dispatch_explore")
        .map(|(_, count)| count)
        .collect();
    assert_eq!(
        explore.len(),
        1,
        "one explore directive existed for the round: {deliveries:?}"
    );
    assert_eq!(
        *explore[0],
        1,
        "the Hub hands an unacked directive out exactly once; a second delivery is what re-ran the \
         round on the snapshot path: {deliveries:?}"
    );
    // The second half is the consequences: the directive the Hub handed out once produced one
    // session, one submission and one completed round. A duplicate execution would spawn a second
    // explore session on the same deterministic snapshot path and submit a second time, which is what
    // the P0-5 redelivery defect did.
    let sessions: Vec<SessionStart> = read_records(&stack.agent_state(), "sessions");
    let explore_sessions = sessions
        .iter()
        .filter(|session| session.profile == "stage2_explore")
        .count();
    assert_eq!(
        explore_sessions, 1,
        "the directive executed once: a second execution spawns a second explore session"
    );
    let explore_submissions = read_records::<SubmissionRecord>(&stack.agent_state(), "submissions")
        .iter()
        .filter(|record| record.endpoint == "/ipc/v1/stage2/submit-explore")
        .count();
    assert_eq!(explore_submissions, 1, "the directive submitted once");

    // -- replaying the captured batch is a no-op --------------------------
    let worker_client = WorkerClient::new(&stack.hub);
    let captured = after_restore
        .iter()
        .find(|record| record.body.contains("stage2_explore_completed"))
        .expect("the replay batch was captured");
    let batch: serde_json::Value =
        serde_json::from_str(&captured.body).expect("the replay batch is JSON");
    let (status, accepted) = worker_client.post("/api/v1/worker/events", batch).await;
    assert_eq!(status, 200, "a duplicate batch is accepted, not errored");
    assert!(
        accepted["ignored_seq_ids"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty()),
        "every event of the duplicate batch is ignored: {accepted}"
    );
    assert!(
        accepted["applied_seq_ids"]
            .as_array()
            .is_none_or(|ids| ids.is_empty()),
        "a duplicate batch applies nothing: {accepted}"
    );
    let ledger_after = hub_event_log(&db_path);
    let mut distinct_after = ledger_after.clone();
    distinct_after.sort_unstable();
    distinct_after.dedup();
    assert_eq!(
        ledger_after.len(),
        distinct_after.len(),
        "the duplicate batch never enters the ledger twice: {ledger_after:?}"
    );
    let brief_after_replay = stack.commander.brief(BRIEF_ID).await;
    assert_eq!(
        brief_after_replay["brief"]["stage2_substate"], brief_after["brief"]["stage2_substate"],
        "a duplicate batch cannot move the state machine again"
    );
    assert_eq!(
        brief_after_replay["round"], brief_after["round"],
        "a duplicate batch cannot rewrite the round's artifacts"
    );
}

/// The `seq_id`s the Hub has in its applied-event ledger.
fn hub_event_log(db_path: &std::path::Path) -> Vec<u64> {
    let connection = rusqlite::Connection::open(db_path).expect("open the Hub database");
    let mut statement = connection
        .prepare("SELECT seq_id FROM worker_event_log ORDER BY seq_id ASC")
        .expect("prepare the ledger query");
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .expect("read the ledger")
        .filter_map(Result::ok)
        .map(|seq| seq as u64)
        .collect()
}

/// How many times the Hub handed out each directive, as `(wire kind, cmd_id) -> count`.
///
/// Read from the tap's copy of the long poll's *answers*: this is the Hub's behaviour, not the
/// Worker's bookkeeping, which is the only way "the directive was re-delivered" can be asserted
/// rather than assumed. A `204 No Content` answer carries no body and contributes nothing.
fn directive_deliveries(stack: &Stack) -> BTreeMap<(String, String), usize> {
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for response in stack.hub.tap.responses_for("/api/v1/worker/poll") {
        let Ok(envelopes) = serde_json::from_str::<Vec<serde_json::Value>>(&response.body) else {
            continue;
        };
        for envelope in envelopes {
            let kind = envelope["command"]["type"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let cmd_id = envelope["cmd_id"].as_str().unwrap_or_default().to_string();
            *counts.entry((kind, cmd_id)).or_insert(0) += 1;
        }
    }
    counts
}
