//! End-to-end verification of `ADR-0024`: archive-driven worktree reclamation,
//! `Subagent Worktree Container` convergence, detached subagent process-group drain,
//! `Reconcile` allowlist orphan GC, unmanaged boundary preservation, `WorktreeHygiene`
//! inspection, and archive-exempt `WorktreeCleanupFailed` alert recovery.
//!
//! All tests isolate `$HOME` and `PI_SUBAGENTS_TEMP_ROOT` inside the stack's `TempDir`
//! so the developer's real `$HOME` and temp directories are never touched.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
    DIAMOND_TICKETS,
};
use panel_e2e::support::pi_script::{
    AskHumanDecisionScript, BriefScript, CompareScript, ExploreScript, ImplementFlowScript,
    ImplementFlowTicketScript, PiScript, SpecQueryScript,
};
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    ProjectHealthCode, CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG,
    CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_RETRY_WORKTREE_CLEANUP, CARD_OPTION_WRAP_UP_GRILL,
};
use panel_worker::doctor::{inspect_project_health, DoctorConfig};
use panel_worker::SandboxMode;
use serde_json::json;

const BRIEF_MERGE: &str = "awr-merge";
const BRIEF_TAG: &str = "awr-tag";
const BRIEF_ARCHIVE: &str = "awr-arch";
const BRIEF_CANCEL: &str = "awr-cancel";
const BRIEF_KEEP: &str = "awr-keep";
const BRIEF_GHOST: &str = "awr-ghost";
const BRIEF_FAIL: &str = "awr-fail";

fn brief_writes(tag: &str) -> Vec<(String, String)> {
    DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            let val = if *file == "crates/delta/src/lib.rs" {
                10
            } else {
                1
            };
            (
                file.to_string(),
                format!(
                    "// {ticket_id} ({tag}): implemented\n\
                     pub fn {marker}() -> u32 {{\n    {val}\n}}\n"
                ),
            )
        })
        .collect()
}

fn ledger_done() -> Vec<ImplementFlowTicketScript> {
    DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, _, _)| ImplementFlowTicketScript {
            ticket_id: ticket_id.to_string(),
            status: "done".to_string(),
            review_status: "passed".to_string(),
            notes: "verified".to_string(),
        })
        .collect()
}

fn build_brief_script(
    project_id: &str,
    brief_id: &str,
    head_sha: &str,
    ask_question: Option<&str>,
) -> BriefScript {
    let report = comparison_report(project_id, brief_id, head_sha);
    let mut proposal = worker_proposal();
    proposal.understanding = format!("Stage 2 proposal for {brief_id}");

    BriefScript {
        head_commit_sha: head_sha.to_string(),
        integration_branch: format!("panel/{brief_id}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(project_id, head_sha))
                .expect("facts serialize"),
            worker_proposal: serde_json::to_value(proposal).expect("proposal serialize"),
            poison: None,
            domain_doc_draft: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: serde_json::to_value(report).expect("report serialize"),
            poison: None,
        },
        spec_query: SpecQueryScript::default(),
        tickets: BTreeMap::new(),
        implement_flow: ImplementFlowScript {
            writes: brief_writes(brief_id),
            commit_message: format!("{brief_id}: implement diamond"),
            ledger_tickets: ledger_done(),
            events_lines: vec![json!({"event": "ticket_done", "brief": brief_id})],
            ask_human_decision: ask_question.map(|q| AskHumanDecisionScript {
                question: q.to_string(),
                options: vec!["keep_strict".to_string(), "relax_guard".to_string()],
                recommended_option: "keep_strict".to_string(),
                context: format!("Decision pause for {brief_id}"),
            }),
            silent_pause_notes: None,
            await_steer_feedback: false,
            cold_resume_hold_until: None,
            rework_writes: Vec::new(),
            rework_commit_message: String::new(),
        },
    }
}

async fn find_card_for(stack: &Stack, brief_id: &str, kind: &str) -> Option<String> {
    let inbox = stack.commander.inbox().await;
    inbox["cards"].as_array().and_then(|arr| {
        arr.iter()
            .find(|c| c["kind"] == kind && c["brief_id"] == brief_id)
            .and_then(|c| c["card_id"].as_str())
            .map(str::to_string)
    })
}

async fn count_open_cards_for(stack: &Stack, brief_id: &str, kind: &str) -> usize {
    let inbox = stack.commander.inbox().await;
    inbox["cards"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|c| c["kind"] == kind && c["brief_id"] == brief_id)
                .count()
        })
        .unwrap_or(0)
}

async fn freeze_brief(stack: &Stack, brief_id: &str, head_sha: &str) {
    let brief = requirement_brief(&stack.project_id, brief_id);
    let (status, body) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": brief, "head_commit_sha": head_sha }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "freeze {brief_id}: {status} {body}"
    );
}

async fn finish_grill_and_approve(stack: &Stack, brief_id: &str) {
    wait_for(
        &format!("stage2_grill card for {brief_id}"),
        STEP_TIMEOUT,
        || async {
            find_card_for(stack, brief_id, "stage2_grill")
                .await
                .is_some()
        },
    )
    .await;
    let grill_id = find_card_for(stack, brief_id, "stage2_grill")
        .await
        .expect("stage2_grill card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
        )
        .await;
    assert!(
        (200..300).contains(&st),
        "finish grill {brief_id}: {st} {res}"
    );

    wait_for(
        &format!("stage2_spec_gate card for {brief_id}"),
        STEP_TIMEOUT,
        || async {
            find_card_for(stack, brief_id, "stage2_spec_gate")
                .await
                .is_some()
        },
    )
    .await;
    let gate_id = find_card_for(stack, brief_id, "stage2_spec_gate")
        .await
        .expect("stage2_spec_gate card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                "open_question_answers": [{
                    "question_id": "q-delta-module",
                    "answer": "yes, add crates/delta"
                }]
            }),
        )
        .await;
    assert!(
        (200..300).contains(&st),
        "approve spec gate {brief_id}: {st} {res}"
    );
}

fn wait_process_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !is_pid_alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn is_pid_alive(pid: u32) -> bool {
    let proc_stat = PathBuf::from(format!("/proc/{pid}/stat"));
    match fs::read_to_string(&proc_stat) {
        Ok(raw) => {
            // Treat zombie (`Z`) as dead for process-drain checks.
            let state = raw
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next());
            state != Some("Z")
        }
        Err(_) => false,
    }
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    let ref_name = format!("refs/heads/{branch}");
    Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &ref_name])
        .current_dir(repo)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn brief_stage_and_archived(stack: &Stack, brief_id: &str) -> (String, Option<i64>) {
    let db_path = stack.repo.temp_dir().join("panel-hub.sqlite3");
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open hub sqlite");
    conn.query_row(
        "SELECT stage, archived_at_ms FROM briefs WHERE brief_id = ?1",
        [brief_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
    )
    .expect("query briefs stage and archived_at_ms")
}

fn brief_archived_at_ms(stack: &Stack, brief_id: &str) -> Option<i64> {
    brief_stage_and_archived(stack, brief_id).1
}

fn tag_exists(repo: &Path, tag: &str) -> bool {
    let ref_name = format!("refs/tags/{tag}");
    Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &ref_name])
        .current_dir(repo)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn create_subagent_child_worktree(
    repo_root: &Path,
    container_dir: &Path,
    name: &str,
    branch: &str,
    start_point: &str,
) -> PathBuf {
    fs::create_dir_all(container_dir).expect("subagent container dir");
    let wt_path = container_dir.join(name);
    let out = Command::new("git")
        .args([
            "worktree",
            "add",
            "-b",
            branch,
            wt_path.to_str().expect("utf8 path"),
            start_point,
        ])
        .current_dir(repo_root)
        .output()
        .expect("git worktree add subagent child");
    assert!(
        out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    wt_path
}

fn spawn_detached_subagent(
    runs_dir: &Path,
    run_id: &str,
    session_id: &str,
    cwd: &Path,
) -> (u32, std::process::Child) {
    let active_runs_dir = runs_dir.join(".active-runs");
    fs::create_dir_all(&active_runs_dir).expect("active-runs dir");
    let run_dir = runs_dir.join(run_id);
    fs::create_dir_all(&run_dir).expect("run dir");

    let child = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn detached sleep subagent");
    let pid = child.id();

    fs::write(active_runs_dir.join(run_id), "active").expect("write active marker");
    let status = json!({
        "sessionId": session_id,
        "state": "running",
        "mode": "single",
        "pid": pid,
        "cwd": cwd.display().to_string(),
    });
    fs::write(
        run_dir.join("status.json"),
        serde_json::to_string(&status).expect("serialize status"),
    )
    .expect("write status.json");

    (pid, child)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_worktree_reclamation_all_four_scenarios() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let fake_home = stack.repo.temp_dir().join("fake-home");
    let subagents_temp = stack.repo.temp_dir().join("pi-subagents-temp");
    fs::create_dir_all(&fake_home).expect("fake home");
    fs::create_dir_all(&subagents_temp).expect("subagents temp root");

    // Isolate HOME and PI_SUBAGENTS_TEMP_ROOT inside tempdir (never pollute real $HOME).
    std::env::set_var("HOME", &fake_home);
    std::env::set_var("PI_SUBAGENTS_TEMP_ROOT", &subagents_temp);

    let runs_dir = subagents_temp.join("async-subagent-runs");
    let worktrees_dir = stack.repo.temp_dir().join("worktrees");
    let project_wt_dir = worktrees_dir.join(&stack.project_id);
    let head = stack.repo.head_sha();

    let mut briefs = BTreeMap::new();
    briefs.insert(
        BRIEF_MERGE.to_string(),
        build_brief_script(&stack.project_id, BRIEF_MERGE, &head, None),
    );
    briefs.insert(
        BRIEF_TAG.to_string(),
        build_brief_script(&stack.project_id, BRIEF_TAG, &head, None),
    );
    briefs.insert(
        BRIEF_ARCHIVE.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_ARCHIVE,
            &head,
            Some("Pause before finishing so archive can drain detached subagent"),
        ),
    );
    briefs.insert(
        BRIEF_CANCEL.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_CANCEL,
            &head,
            Some("Pause before finishing so cancel can drain detached subagent"),
        ),
    );
    briefs.insert(
        BRIEF_KEEP.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_KEEP,
            &head,
            Some("Stay paused so Reconcile preserves unarchived worktree"),
        ),
    );
    briefs.insert(
        BRIEF_FAIL.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_FAIL,
            &head,
            Some("Pause so parent chmod 0o555 triggers WorktreeCleanupFailed"),
        ),
    );

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_MERGE.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: format!("panel/{BRIEF_MERGE}/integration"),
        briefs,
        ..PiScript::default()
    });

    let mut cfg = stack.worker_config();
    cfg.max_concurrent_sessions = 4;
    cfg.worktrees_dir = Some(worktrees_dir.clone());
    stack.start_worker_with(cfg.clone()).await;

    // Wait for baseline sync.
    wait_for("initial baseline sync", STEP_TIMEOUT, || async {
        let (_, detail) = stack
            .commander
            .get(&format!("/api/v1/projects/{}", stack.project_id))
            .await;
        detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
    })
    .await;

    // =========================================================================
    // Scenario 1A: Stage 4 LocalMerge auto-archive & subagent container cleanup
    // =========================================================================
    freeze_brief(&stack, BRIEF_MERGE, &head).await;
    finish_grill_and_approve(&stack, BRIEF_MERGE).await;
    wait_for("stage4 card for awr-merge", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_MERGE, "stage4_sign_off")
            .await
            .is_some()
    })
    .await;

    let merge_int_wt = project_wt_dir.join(format!("{BRIEF_MERGE}-integration"));
    let merge_sub_container = project_wt_dir.join(format!("{BRIEF_MERGE}-subagents"));
    let merge_symlink = fake_home
        .join("worktrees")
        .join(format!("{BRIEF_MERGE}-integration"));
    assert!(
        merge_int_wt.exists(),
        "integration worktree should exist before merge"
    );
    assert!(
        merge_sub_container.exists(),
        "subagent container should exist before merge"
    );
    assert!(
        fs::symlink_metadata(&merge_symlink)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false),
        "managed symlink should exist under fake $HOME/worktrees"
    );

    let merge_sub_branch = "pi-subagents/awr-merge-s1";
    let merge_sub_wt = create_subagent_child_worktree(
        stack.repo.root(),
        &merge_sub_container,
        "pi-worktree-sub1",
        merge_sub_branch,
        &head,
    );
    assert!(merge_sub_wt.exists());
    assert!(branch_exists(stack.repo.root(), merge_sub_branch));

    // Seed .scratch/awr-merge/spec.md as Stage 2 materialization would have left it.
    stack.repo.write(
        &format!(".scratch/{BRIEF_MERGE}/spec.md"),
        "# awr-merge\n\n> **Status:** In Progress\n",
    );

    let merge_card = find_card_for(&stack, BRIEF_MERGE, "stage4_sign_off")
        .await
        .expect("awr-merge stage4 card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{merge_card}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!((200..300).contains(&st), "accept_and_merge: {st} {res}");

    wait_for(
        "awr-merge auto-archived and reclaimed",
        STEP_TIMEOUT,
        || async {
            let archived = brief_archived_at_ms(&stack, BRIEF_MERGE).is_some();
            archived
                && !merge_int_wt.exists()
                && !merge_sub_container.exists()
                && fs::symlink_metadata(&merge_symlink).is_err()
        },
    )
    .await;

    let merge_spec = stack.repo.read(&format!(".scratch/{BRIEF_MERGE}/spec.md"));
    assert!(
        merge_spec.contains("> **Status:** Merged"),
        "expected Merged banner in spec.md, got:\n{merge_spec}"
    );
    assert!(
        !branch_exists(
            stack.repo.root(),
            &format!("panel/{BRIEF_MERGE}/integration")
        ),
        "LocalMerge must delete panel/{BRIEF_MERGE}/integration"
    );
    assert!(
        !branch_exists(stack.repo.root(), merge_sub_branch),
        "LocalMerge must delete {merge_sub_branch}"
    );

    // =========================================================================
    // Scenario 1B: Stage 4 TagArchive auto-archive & subagent container cleanup
    // =========================================================================
    let head_after_merge = stack.repo.head_sha();
    freeze_brief(&stack, BRIEF_TAG, &head_after_merge).await;
    finish_grill_and_approve(&stack, BRIEF_TAG).await;
    wait_for("stage4 card for awr-tag", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_TAG, "stage4_sign_off")
            .await
            .is_some()
    })
    .await;

    let tag_int_wt = project_wt_dir.join(format!("{BRIEF_TAG}-integration"));
    let tag_sub_container = project_wt_dir.join(format!("{BRIEF_TAG}-subagents"));
    let tag_symlink = fake_home
        .join("worktrees")
        .join(format!("{BRIEF_TAG}-integration"));
    let tag_sub_branch = "pi-subagents/awr-tag-s2";
    let tag_sub_wt = create_subagent_child_worktree(
        stack.repo.root(),
        &tag_sub_container,
        "pi-worktree-sub2",
        tag_sub_branch,
        &head_after_merge,
    );
    assert!(tag_sub_wt.exists());
    assert!(branch_exists(stack.repo.root(), tag_sub_branch));

    // Seed .scratch/awr-tag/spec.md as Stage 2 materialization would have left it.
    stack.repo.write(
        &format!(".scratch/{BRIEF_TAG}/spec.md"),
        "# awr-tag\n\n> **Status:** In Progress\n",
    );

    let tag_card = find_card_for(&stack, BRIEF_TAG, "stage4_sign_off")
        .await
        .expect("awr-tag stage4 card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{tag_card}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_TAG }),
        )
        .await;
    assert!((200..300).contains(&st), "accept_and_tag: {st} {res}");

    wait_for(
        "awr-tag auto-archived and reclaimed",
        STEP_TIMEOUT,
        || async {
            let archived = brief_archived_at_ms(&stack, BRIEF_TAG).is_some();
            archived
                && !tag_int_wt.exists()
                && !tag_sub_container.exists()
                && fs::symlink_metadata(&tag_symlink).is_err()
        },
    )
    .await;

    let tag_spec = stack.repo.read(&format!(".scratch/{BRIEF_TAG}/spec.md"));
    assert!(
        tag_spec.contains("> **Status:** Accepted (Tagged)"),
        "expected Accepted (Tagged) banner in spec.md, got:\n{tag_spec}"
    );
    assert!(
        tag_exists(stack.repo.root(), &format!("panel/{BRIEF_TAG}/accepted")),
        "TagArchive must keep refs/tags/panel/{BRIEF_TAG}/accepted"
    );
    assert!(
        !branch_exists(stack.repo.root(), tag_sub_branch),
        "TagArchive must delete {tag_sub_branch}"
    );

    // =========================================================================
    // Scenario 2A: Active POST /api/v1/briefs/{id}/archive with detached subagent
    // =========================================================================
    freeze_brief(&stack, BRIEF_ARCHIVE, &head_after_merge).await;
    finish_grill_and_approve(&stack, BRIEF_ARCHIVE).await;
    wait_for(
        "stage3 decision card for awr-arch",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_ARCHIVE, "stage3_blocked_question")
                .await
                .is_some()
        },
    )
    .await;

    let arch_int_wt = project_wt_dir.join(format!("{BRIEF_ARCHIVE}-integration"));
    let arch_sub_container = project_wt_dir.join(format!("{BRIEF_ARCHIVE}-subagents"));
    let arch_symlink = fake_home
        .join("worktrees")
        .join(format!("{BRIEF_ARCHIVE}-integration"));
    let arch_sub_cwd = arch_sub_container.join("pi-worktree-live");
    fs::create_dir_all(&arch_sub_cwd).expect("arch sub cwd");
    let (arch_pid, mut arch_child) =
        spawn_detached_subagent(&runs_dir, "run-arch-live", "sess-arch-1", &arch_sub_cwd);

    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/briefs/{BRIEF_ARCHIVE}/archive"),
            json!({}),
        )
        .await;
    assert!((200..300).contains(&st), "archive awr-arch: {st} {res}");
    assert!(
        res["archived_at_ms"].is_i64(),
        "archive response must include archived_at_ms: {res}"
    );

    wait_for("awr-arch reclaimed and drained", STEP_TIMEOUT, || async {
        !arch_int_wt.exists()
            && !arch_sub_container.exists()
            && fs::symlink_metadata(&arch_symlink).is_err()
            && !branch_exists(
                stack.repo.root(),
                &format!("panel/{BRIEF_ARCHIVE}/integration"),
            )
    })
    .await;
    assert!(
        wait_process_dead(arch_pid, Duration::from_secs(5)),
        "detached subagent pid {arch_pid} must be terminated on archive"
    );
    let _ = arch_child.wait();

    assert_eq!(
        count_open_cards_for(&stack, BRIEF_ARCHIVE, "stage3_blocked_question").await,
        0,
        "open workflow cards must be closed on archive"
    );
    let (arch_stage, arch_archived) = brief_stage_and_archived(&stack, BRIEF_ARCHIVE);
    assert_eq!(arch_stage, "cancelled");
    assert!(arch_archived.is_some());

    let arch_spec = stack
        .repo
        .read(&format!(".scratch/{BRIEF_ARCHIVE}/spec.md"));
    assert!(
        arch_spec.contains("> **Status:** Closed (Archived)"),
        "expected Closed (Archived) banner in spec.md, got:\n{arch_spec}"
    );

    // =========================================================================
    // Scenario 2B: Active POST /api/v1/briefs/{id}/cancel with detached subagent
    // =========================================================================
    freeze_brief(&stack, BRIEF_CANCEL, &head_after_merge).await;
    finish_grill_and_approve(&stack, BRIEF_CANCEL).await;
    wait_for(
        "stage3 decision card for awr-cancel",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_CANCEL, "stage3_blocked_question")
                .await
                .is_some()
        },
    )
    .await;

    let cancel_int_wt = project_wt_dir.join(format!("{BRIEF_CANCEL}-integration"));
    let cancel_sub_container = project_wt_dir.join(format!("{BRIEF_CANCEL}-subagents"));
    let cancel_symlink = fake_home
        .join("worktrees")
        .join(format!("{BRIEF_CANCEL}-integration"));
    let cancel_sub_cwd = cancel_sub_container.join("pi-worktree-live");
    fs::create_dir_all(&cancel_sub_cwd).expect("cancel sub cwd");
    let (cancel_pid, mut cancel_child) = spawn_detached_subagent(
        &runs_dir,
        "run-cancel-live",
        "sess-cancel-1",
        &cancel_sub_cwd,
    );

    let (st, res) = stack
        .commander
        .post(&format!("/api/v1/briefs/{BRIEF_CANCEL}/cancel"), json!({}))
        .await;
    assert!((200..300).contains(&st), "cancel awr-cancel: {st} {res}");

    wait_for("awr-cancel reclaimed and drained", STEP_TIMEOUT, || async {
        !cancel_int_wt.exists()
            && !cancel_sub_container.exists()
            && fs::symlink_metadata(&cancel_symlink).is_err()
            && !branch_exists(
                stack.repo.root(),
                &format!("panel/{BRIEF_CANCEL}/integration"),
            )
    })
    .await;
    assert!(
        wait_process_dead(cancel_pid, Duration::from_secs(5)),
        "detached subagent pid {cancel_pid} must be terminated on cancel"
    );
    let _ = cancel_child.wait();

    assert_eq!(
        count_open_cards_for(&stack, BRIEF_CANCEL, "stage3_blocked_question").await,
        0,
        "open workflow cards must be closed on cancel"
    );
    let (cancel_stage, cancel_archived) = brief_stage_and_archived(&stack, BRIEF_CANCEL);
    assert_eq!(cancel_stage, "cancelled");
    assert!(cancel_archived.is_some());

    let cancel_spec = stack.repo.read(&format!(".scratch/{BRIEF_CANCEL}/spec.md"));
    assert!(
        cancel_spec.contains("> **Status:** Closed (Archived)"),
        "expected Closed (Archived) banner in spec.md, got:\n{cancel_spec}"
    );

    // =========================================================================
    // Scenario 3: Reconcile allowlist orphan GC & unmanaged protection boundary
    // =========================================================================
    freeze_brief(&stack, BRIEF_KEEP, &head_after_merge).await;
    finish_grill_and_approve(&stack, BRIEF_KEEP).await;
    wait_for(
        "stage3 decision card for awr-keep",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_KEEP, "stage3_blocked_question")
                .await
                .is_some()
        },
    )
    .await;

    let keep_int_wt = project_wt_dir.join(format!("{BRIEF_KEEP}-integration"));
    assert!(keep_int_wt.exists(), "awr-keep worktree must exist");

    // Stop worker before planting orphan/archived/prunable/unmanaged checkouts.
    if let Some(worker) = stack.worker.take() {
        worker.stop().await;
    }

    // 1. Archived brief leftover worktree.
    let arch_orphan_wt = project_wt_dir.join(format!("{BRIEF_ARCHIVE}-integration"));
    fs::create_dir_all(&arch_orphan_wt).expect("plant archived orphan dir");
    // 2. Unknown brief ghost worktree.
    let ghost_wt = project_wt_dir.join(format!("{BRIEF_GHOST}-integration"));
    fs::create_dir_all(&ghost_wt).expect("plant ghost orphan dir");
    // 3. Prunable git worktree registration (directory deleted behind git's back).
    let prunable_dir = stack.repo.temp_dir().join("prunable-wt");
    let out = Command::new("git")
        .args([
            "worktree",
            "add",
            "--detach",
            prunable_dir.to_str().expect("utf8 path"),
            &head_after_merge,
        ])
        .current_dir(stack.repo.root())
        .output()
        .expect("git worktree add prunable");
    assert!(out.status.success(), "add prunable worktree");
    fs::remove_dir_all(&prunable_dir).expect("delete prunable dir");
    // 4. Unmanaged manual developer worktree under $HOME/worktrees/<repo_name>/pi-worktree-manual.
    let repo_name = stack
        .repo
        .root()
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo");
    let unmanaged_wt = fake_home
        .join("worktrees")
        .join(repo_name)
        .join("pi-worktree-manual");
    let out = Command::new("git")
        .args([
            "worktree",
            "add",
            "--detach",
            unmanaged_wt.to_str().expect("utf8 path"),
            &head_after_merge,
        ])
        .current_dir(stack.repo.root())
        .output()
        .expect("git worktree add unmanaged");
    assert!(out.status.success(), "add unmanaged worktree");

    // Verify doctor reports WorktreeHygiene before Reconcile sweeps the orphans.
    let mut doctor_cfg = DoctorConfig::new(stack.repo.root());
    doctor_cfg.worktrees_dir = Some(worktrees_dir.clone());
    doctor_cfg.project_id = Some(stack.project_id.clone());
    doctor_cfg.home_dir = Some(fake_home.clone());
    doctor_cfg.sandbox_mode = SandboxMode::Off;
    let findings = inspect_project_health(&doctor_cfg);
    assert!(
        findings
            .iter()
            .any(|f| f.code == ProjectHealthCode::WorktreeHygiene),
        "doctor must report WorktreeHygiene when orphans/prunable/unmanaged exist: {findings:#?}"
    );

    // Restart worker -> ReconcileDirective runs Mark-and-Sweep GC.
    stack.start_worker_with(cfg).await;

    wait_for(
        "Reconcile sweeps archived/ghost orphans and prunes stale registration",
        STEP_TIMEOUT,
        || async {
            let wt_list = String::from_utf8_lossy(
                &Command::new("git")
                    .args(["worktree", "list", "--porcelain"])
                    .current_dir(stack.repo.root())
                    .output()
                    .expect("git worktree list")
                    .stdout,
            )
            .to_string();
            !arch_orphan_wt.exists() && !ghost_wt.exists() && !wt_list.contains("prunable-wt")
        },
    )
    .await;

    assert!(
        keep_int_wt.exists(),
        "Reconcile must preserve unarchived awr-keep worktree"
    );
    assert!(
        unmanaged_wt.exists(),
        "Reconcile must preserve unmanaged manual pi-worktree-manual checkout"
    );

    // =========================================================================
    // Scenario 4: 0o555 parent dir triggers archive-exempt WorktreeCleanupFailed
    //             and retry_worktree_cleanup completes teardown cleanly
    // =========================================================================
    freeze_brief(&stack, BRIEF_FAIL, &head_after_merge).await;
    finish_grill_and_approve(&stack, BRIEF_FAIL).await;
    wait_for(
        "stage3 decision card for awr-fail",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_FAIL, "stage3_blocked_question")
                .await
                .is_some()
        },
    )
    .await;

    let fail_int_wt = project_wt_dir.join(format!("{BRIEF_FAIL}-integration"));
    assert!(fail_int_wt.exists(), "awr-fail worktree must exist");

    // Make parent directory read-only (0o555) so neither unlink nor move-aside rename succeeds.
    fs::set_permissions(&project_wt_dir, fs::Permissions::from_mode(0o555))
        .expect("chmod 0o555 project_wt_dir");

    let (st, res) = stack
        .commander
        .post(&format!("/api/v1/briefs/{BRIEF_FAIL}/archive"), json!({}))
        .await;
    assert!((200..300).contains(&st), "archive awr-fail: {st} {res}");

    // Ensure the archive-exempt WorktreeCleanupFailed alert card appears in inbox.
    wait_for(
        "archive-exempt WorktreeCleanupFailed alert card",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_FAIL, "worktree_cleanup_failed")
                .await
                .is_some()
        },
    )
    .await;

    let alert_card = find_card_for(&stack, BRIEF_FAIL, "worktree_cleanup_failed")
        .await
        .expect("worktree_cleanup_failed card");

    // Restore parent directory write permission (0o755) before retrying cleanup.
    fs::set_permissions(&project_wt_dir, fs::Permissions::from_mode(0o755))
        .expect("restore 0o755 project_wt_dir");

    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{alert_card}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_RETRY_WORKTREE_CLEANUP }),
        )
        .await;
    assert!(
        (200..300).contains(&st),
        "retry_worktree_cleanup: {st} {res}"
    );

    wait_for(
        "retry_worktree_cleanup removes residual awr-fail worktrees",
        STEP_TIMEOUT,
        || async {
            let any_fail_entry = fs::read_dir(&project_wt_dir)
                .ok()
                .map(|entries| {
                    entries.flatten().any(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with(&format!("{BRIEF_FAIL}-"))
                    })
                })
                .unwrap_or(false);
            !any_fail_entry
        },
    )
    .await;

    // Wait briefly to confirm no new WorktreeCleanupFailed alert card is reopened.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        count_open_cards_for(&stack, BRIEF_FAIL, "worktree_cleanup_failed").await,
        0,
        "WorktreeCleanupFailed card must not reopen after successful retry"
    );
}
