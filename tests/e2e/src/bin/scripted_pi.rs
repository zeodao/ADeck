//! A deterministic stand-in for `pi --mode rpc`, driven by a script file.
//!
//! The Worker really spawns this process for every managed session
//! ([`panel_worker::drivers::PiDriver`]): it speaks the JSONL RPC protocol on `stdin`/`stdout`,
//! performs real Git work inside the worktree it is given, and talks to the Worker's loopback IPC
//! server over HTTP with the token from its environment. Nothing about the Worker's side is stubbed;
//! only the model behind the agent is replaced.
//!
//! Role dispatch is the `PANEL_PROFILE` the driver injects:
//!
//! * `stage2_explore` — observe the read-only snapshot from the inside, then submit Stage 2.1. When
//!   the script carries a [`Poison`](panel_e2e::support::pi_script::Poison), the *first* submission
//!   in the turn carries the three redline violations and the second one, in the same turn, is
//!   clean: that is the in-turn `422` self-repair loop.
//! * `stage2_compare` — submit Stage 2.3.
//! * `stage3_ticket` — implement the ticket, then repair on the verification feedback the
//!   `verify_loop` steers back into the same session: a Phase A failure is fixed by another commit,
//!   a Phase B conflict is absorbed by merging the integration branch and committing the union.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use panel_e2e::support::pi_script::{
    state_dir_from, PiScript, PromptRecord, SessionStart, SnapshotObservation, SubmissionRecord,
    TicketRecord, SCRIPT_FILE_NAME,
};
use panel_protocol::{
    ComparisonReport, LocalIpcRequest, ProposalBody, SanitizedRepoFacts,
    Stage2CompareSubmitRequest, Stage2ExploreSubmitRequest, IPC_TOKEN_HEADER,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(state_root) = state_dir_from(&cwd) else {
        // No script: behave like a `pi` that has nothing to do, so a misconfigured run fails on an
        // assertion instead of hanging the suite.
        eprintln!(
            "scripted-pi: no agent-script directory found from {}",
            cwd.display()
        );
        return;
    };
    let script: PiScript = match std::fs::read_to_string(state_root.join(SCRIPT_FILE_NAME))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
    {
        Some(script) => script,
        None => {
            eprintln!("scripted-pi: could not read {}", SCRIPT_FILE_NAME);
            return;
        }
    };
    let state = state_root.join("state");

    let session_id = std::env::var("PANEL_SESSION_ID").unwrap_or_default();
    let profile = std::env::var("PANEL_PROFILE").unwrap_or_default();
    let ticket_id = std::env::var("PANEL_TICKET_ID").ok();
    let ipc_url = std::env::var("PANEL_IPC_URL").unwrap_or_default();
    let ipc_token = std::env::var("PANEL_IPC_TOKEN").unwrap_or_default();

    append_record(
        &state,
        "sessions",
        &session_id,
        &SessionStart {
            session_id: session_id.clone(),
            profile: profile.clone(),
            cwd: cwd.display().to_string(),
            args: std::env::args().skip(1).collect(),
        },
    );

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match record.get("type").and_then(|kind| kind.as_str()) {
            Some("prompt") => {
                let message = record
                    .get("message")
                    .and_then(|message| message.as_str())
                    .unwrap_or_default()
                    .to_string();
                append_record(
                    &state,
                    "prompts",
                    &format!("{session_id}-{}", now_sequence(&state, "prompts")),
                    &PromptRecord {
                        session_id: session_id.clone(),
                        profile: profile.clone(),
                        ticket_id: ticket_id.clone(),
                        message: message.clone(),
                    },
                );
                emit("agent_start");
                let context = SessionContext {
                    state: &state,
                    script: &script,
                    session_id: &session_id,
                    turn: now_sequence(&state, "prompts") as u32,
                    ticket_id: ticket_id.as_deref(),
                    ipc_url: &ipc_url,
                    ipc_token: &ipc_token,
                    cwd: &cwd,
                };
                match profile.as_str() {
                    "stage2_explore" => context.explore().await,
                    "stage2_compare" => context.compare().await,
                    "stage3_ticket" => context.ticket(&message),
                    other => eprintln!("scripted-pi: no behaviour for profile {other:?}"),
                }
                emit("turn_end");
                emit_settled();
            }
            Some("abort") => {
                // A cooperative abort: the driver kills the group if this is not enough.
                std::process::exit(0);
            }
            _ => {}
        }
    }
}

/// Everything one prompt handler needs.
struct SessionContext<'a> {
    state: &'a Path,
    script: &'a PiScript,
    session_id: &'a str,
    turn: u32,
    ticket_id: Option<&'a str>,
    ipc_url: &'a str,
    ipc_token: &'a str,
    cwd: &'a Path,
}

impl SessionContext<'_> {
    /// Stage 2.1: observe the snapshot, then submit — twice when the first submission is poisoned.
    async fn explore(&self) {
        let observation = observe_snapshot(self.cwd, self.script);
        append_record(
            self.state,
            "snapshots",
            &format!("{}-explore", self.session_id),
            &observation,
        );
        emit_tool("read", "<REPO_ROOT>/crates/beta/src/lib.rs");
        if let Some(hold) = &self.script.explore.hold_until {
            hold_until(Path::new(hold));
        }

        let facts: SanitizedRepoFacts =
            serde_json::from_value(self.script.explore.repo_facts.clone())
                .expect("the script carries a well-formed SanitizedRepoFacts");
        let proposal: ProposalBody =
            serde_json::from_value(self.script.explore.worker_proposal.clone())
                .expect("the script carries a well-formed ProposalBody");

        let request = Stage2ExploreSubmitRequest {
            session_id: self.session_id.to_string(),
            brief_id: self.script.brief_id.clone(),
            proposal_round: 1,
            head_commit_sha: self.script.head_commit_sha.clone(),
            repo_facts: match &self.script.explore.poison {
                Some(poison) => poisoned_facts(&facts, poison),
                None => facts.clone(),
            },
            worker_proposal: proposal.clone(),
        };
        let refused = self
            .submit(
                1,
                "stage2-explore",
                LocalIpcRequest::Stage2SubmitExplore(request),
            )
            .await;
        if refused == 422 && self.script.explore.poison.is_some() {
            // The same turn, the same session: the agent repairs the three violations it was told
            // about. This is the redline's in-turn self-repair, not a retry of the whole round.
            self.submit(
                2,
                "stage2-explore",
                LocalIpcRequest::Stage2SubmitExplore(Stage2ExploreSubmitRequest {
                    session_id: self.session_id.to_string(),
                    brief_id: self.script.brief_id.clone(),
                    proposal_round: 1,
                    head_commit_sha: self.script.head_commit_sha.clone(),
                    repo_facts: facts,
                    worker_proposal: proposal,
                }),
            )
            .await;
        }
    }

    /// Stage 2.3: submit the comparison report the script carries.
    async fn compare(&self) {
        let report: ComparisonReport = serde_json::from_value(self.script.compare.report.clone())
            .expect("the script carries a well-formed ComparisonReport");
        emit_tool("grep", "mcp_proposal.assumptions");
        self.submit(
            1,
            "stage2-compare",
            LocalIpcRequest::Stage2SubmitCompare(Stage2CompareSubmitRequest {
                session_id: self.session_id.to_string(),
                brief_id: self.script.brief_id.clone(),
                proposal_round: 1,
                head_commit_sha: self.script.head_commit_sha.clone(),
                report,
            }),
        )
        .await;
    }

    /// Stage 3: implement the ticket, then repair whatever the verifier steers back.
    fn ticket(&self, message: &str) {
        let ticket_id = self.ticket_id.unwrap_or("unbound").to_string();
        let Some(script) = self.script.tickets.get(&ticket_id) else {
            eprintln!("scripted-pi: no script for ticket {ticket_id}");
            return;
        };
        let record_path = self.state.join("tickets");
        std::fs::create_dir_all(&record_path).expect("ticket state dir");
        let record_file = record_path.join(format!("{ticket_id}.json"));
        let mut record: TicketRecord = std::fs::read_to_string(&record_file)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(|| TicketRecord {
                ticket_id: ticket_id.clone(),
                started_at_ms: now_ms(),
                ..TicketRecord::default()
            });

        if message.contains("Phase A (VerifyingTicket)") {
            emit_tool("edit", "<REPO_ROOT>/scripts/check.sh");
            write_files(self.cwd, &script.repair_writes);
            let message = if script.repair_commit_message.is_empty() {
                format!("{ticket_id}: repair the Phase A failure")
            } else {
                script.repair_commit_message.clone()
            };
            record.commits.push(commit(self.cwd, &message));
            record.actions.push("phase_a_repair".to_string());
        } else if message.contains("Phase B (MergingIntegration)") {
            // The verifier names the branch it could not merge, in backticks; an agent reads that.
            let branch = integration_branch_from(message)
                .or_else(|| self.script.integration_branch.is_empty().then(String::new))
                .unwrap_or_else(|| self.script.integration_branch.clone());
            emit_tool("bash", &format!("git merge {branch}"));
            let (conflicted, _) = merge_integration(self.cwd, &branch);
            write_files(self.cwd, &script.conflict_writes);
            stage_all(self.cwd);
            let sha = commit_allowing_merge(
                self.cwd,
                &format!("{ticket_id}: absorb the integration branch"),
            );
            record.commits.push(sha);
            record.actions.push("phase_b_conflict".to_string());
            record.conflicted_paths = conflicted;
        } else {
            emit_tool("write", "<REPO_ROOT>/crates/alpha/src/lib.rs");
            write_files(self.cwd, &script.writes);
            write_files(self.cwd, &script.out_of_bounds_writes);
            let message = if script.commit_message.is_empty() {
                format!("{ticket_id}: implement the ticket")
            } else {
                script.commit_message.clone()
            };
            record.commits.push(commit(self.cwd, &message));
            record.actions.push("initial".to_string());
        }
        record.finished_at_ms = now_ms();
        std::fs::write(
            &record_file,
            serde_json::to_string_pretty(&record).expect("ticket record serializes"),
        )
        .expect("ticket record written");
    }

    /// POST one `LocalIpcRequest` to the Worker's loopback IPC server and record the verdict.
    async fn submit(&self, attempt: u32, name: &str, request: LocalIpcRequest) -> u16 {
        let endpoint = request.endpoint();
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}{endpoint}", self.ipc_url))
            .header(IPC_TOKEN_HEADER, self.ipc_token)
            .header("content-type", "application/json")
            .body(serde_json::to_string(&request).expect("a LocalIpcRequest always serializes"))
            .send()
            .await
            .expect("the Worker's IPC server is running");
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
        let violation_codes = body
            .get("data")
            .and_then(|data| data.get("violations"))
            .and_then(|violations| violations.as_array())
            .map(|violations| {
                violations
                    .iter()
                    .filter_map(|violation| violation.get("code").and_then(|code| code.as_str()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        append_record(
            self.state,
            "submissions",
            &format!("{name}-{}-{attempt}", self.session_id),
            &SubmissionRecord {
                session_id: self.session_id.to_string(),
                endpoint: endpoint.to_string(),
                attempt,
                turn: self.turn,
                status,
                body,
                violation_codes,
            },
        );
        status
    }
}

/// Replace the clean contract facts with one that carries all three redline violations.
fn poisoned_facts(
    facts: &SanitizedRepoFacts,
    poison: &panel_e2e::support::pi_script::Poison,
) -> SanitizedRepoFacts {
    let mut facts = facts.clone();
    let signature = format!(
        "{}\n{}\n{}",
        poison.secret, poison.private_ip, poison.implementation_body
    );
    facts.public_contracts.insert(
        0,
        panel_protocol::PublicContractFact {
            path: format!(
                "<REPO_ROOT>/{}",
                poison.field.trim_start_matches("<REPO_ROOT>/")
            ),
            item_kind: panel_protocol::ContractItemKind::Function,
            signature,
        },
    );
    facts.constraints_and_debt.push(format!(
        "operator-only endpoint http://{}",
        poison.private_ip
    ));
    facts
}

/// Observe the read-only snapshot from inside the session's own working directory.
fn observe_snapshot(cwd: &Path, script: &PiScript) -> SnapshotObservation {
    let head_ref = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let head_sha = git(cwd, &["rev-parse", "HEAD"]);
    let probe = cwd.join(".scripted-pi-write-probe");
    let writable = std::fs::write(&probe, b"probe").is_ok();
    if writable {
        let _ = std::fs::remove_file(&probe);
    }
    let dirty_path = script.repo_root.join("crates/beta/src/lib.rs");
    SnapshotObservation {
        head_ref,
        head_sha,
        writable,
        main_worktree_dirty_file: std::fs::read_to_string(dirty_path).unwrap_or_default(),
        inside_repo_root: cwd.starts_with(&script.repo_root),
    }
}

fn write_files(root: &Path, files: &[(String, String)]) {
    for (relative, contents) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, contents).expect("the worktree accepts the write");
    }
}

/// The `panel/<brief_id>/integration` branch named in a Phase B diagnosis.
fn integration_branch_from(message: &str) -> Option<String> {
    let mut rest = message;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let end = after.find('`')?;
        let candidate = &after[..end];
        if candidate.ends_with("/integration") {
            return Some(candidate.to_string());
        }
        rest = &after[end + 1..];
    }
    None
}

fn merge_integration(cwd: &Path, branch: &str) -> (Vec<String>, String) {
    let output = git_output(cwd, &["merge", "--no-edit", branch]);
    let mut conflicted = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(path) = trimmed.strip_prefix("CONFLICT (content): Merge conflict in ") {
            conflicted.push(path.trim().to_string());
        }
    }
    if conflicted.is_empty() {
        // `git merge` prints the conflicting paths in `git status`, which is the stable source.
        let status = git(cwd, &["diff", "--name-only", "--diff-filter=U"]);
        conflicted = status
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
    }
    (conflicted, output)
}

fn stage_all(cwd: &Path) {
    let _ = git_output(cwd, &["add", "-A"]);
}

fn commit(cwd: &Path, message: &str) -> String {
    let _ = git_output(cwd, &["add", "-A"]);
    let _ = git_output(cwd, &["commit", "--quiet", "-m", message]);
    git(cwd, &["rev-parse", "HEAD"])
}

fn commit_allowing_merge(cwd: &Path, message: &str) -> String {
    let _ = git_output(cwd, &["add", "-A"]);
    let _ = git_output(cwd, &["commit", "--quiet", "--no-edit", "-m", message]);
    git(cwd, &["rev-parse", "HEAD"])
}

fn git(cwd: &Path, args: &[&str]) -> String {
    git_output(cwd, args).trim().to_string()
}

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            "user.name=scripted pi",
            "-c",
            "user.email=pi@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}

fn append_record<T: serde::Serialize>(state: &Path, dir: &str, name: &str, record: &T) {
    let dir = state.join(dir);
    std::fs::create_dir_all(&dir).expect("state directory");
    std::fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_string_pretty(record).expect("record serializes"),
    )
    .expect("record written");
}

fn count_records(state: &Path, dir: &str) -> usize {
    std::fs::read_dir(state.join(dir))
        .map(|list| {
            list.flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .count()
        })
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

fn now_sequence(state: &Path, dir: &str) -> usize {
    count_records(state, dir) + 1
}

/// Wait (bounded) for the harness's release file, so a scenario can act while the round is open.
fn hold_until(path: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !path.exists() {
        if std::time::Instant::now() >= deadline {
            eprintln!("scripted-pi: timed out waiting for {}", path.display());
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn emit(record_type: &str) {
    println!("{}", serde_json::json!({ "type": record_type }));
    let _ = std::io::stdout().flush();
}

fn emit_settled() {
    // The record sequence a real `pi --mode rpc` run emits at the end of one prompt.
    println!(
        "{}",
        serde_json::json!({ "type": "agent_end", "messages": [], "willRetry": false })
    );
    println!("{}", serde_json::json!({ "type": "agent_settled" }));
    let _ = std::io::stdout().flush();
}

fn emit_tool(tool_name: &str, target: &str) {
    println!(
        "{}",
        serde_json::json!({
            "type": "tool_execution_start",
            "toolCallId": format!("call-{tool_name}"),
            "toolName": tool_name,
            "args": { "target": target }
        })
    );
    println!(
        "{}",
        serde_json::json!({
            "type": "tool_execution_end",
            "toolCallId": format!("call-{tool_name}"),
            "toolName": tool_name,
            "result": { "content": [{ "type": "text", "text": "ok" }] },
            "isError": false
        })
    );
    let _ = std::io::stdout().flush();
}
