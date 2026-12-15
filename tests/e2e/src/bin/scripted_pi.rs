//! A deterministic stand-in for `pi --mode rpc`, driven by a script file.
//!
//! The Worker really spawns this process for every managed session
//! ([`panel_worker::drivers::PiDriver`]): it speaks the JSONL RPC protocol on `stdin`/`stdout`,
//! performs real Git work inside the worktree it is given, and — for Stage 2 — submits through the
//! **real L1 extension** (`packages/pi-panel-bridge`) via the entry point the script names, so the
//! code that turns the Worker's `422` into an in-turn `isError: true` tool result is the shipped one.
//! Nothing on the Worker's side is stubbed; only the model behind the agent is replaced.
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
    append_record, ComparePoison, CompareScript, ExploreScript, GateProbeRecord,
    ImplementFlowScript, PiScript, PromptRecord, RepairPhase, SessionStart, SnapshotObservation,
    SpecQueryScript, SteerRecord, SubmissionRecord, TicketRecord, TicketScript,
};
use panel_e2e::support::repo::agent_git_output;
use panel_protocol::{ComparisonReport, ProposalBody, SanitizedRepoFacts};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // No script: behave like a `pi` that has nothing to do, so a misconfigured run fails on an
    // assertion instead of hanging the suite.
    let Some((state_root, script)) = PiScript::discover(&cwd) else {
        eprintln!(
            "scripted-pi: no readable agent script found from {}",
            cwd.display()
        );
        return;
    };
    let state = state_root.join("state");

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--print") {
        run_spec_query_print(&args, &script);
        return;
    }

    let session_id = std::env::var("PANEL_SESSION_ID").unwrap_or_default();
    let profile = std::env::var("PANEL_PROFILE").unwrap_or_default();
    let env_brief_id = std::env::var("PANEL_BRIEF_ID").ok();
    let ticket_id = std::env::var("PANEL_TICKET_ID").ok();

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
    let mut lines = stdin.lock().lines();
    let mut turn: u32 = 0;
    while let Some(Ok(line)) = lines.next() {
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
                turn += 1;
                append_record(
                    &state,
                    "prompts",
                    &format!("{session_id}-{}-{turn}", std::process::id()),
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
                    brief_id: env_brief_id.as_deref(),
                    turn,
                    ticket_id: ticket_id.as_deref(),
                    cwd: &cwd,
                };
                let mut custom_end_emitted = false;
                match profile.as_str() {
                    "stage2_explore" => context.explore().await,
                    "stage2_compare" => context.compare().await,
                    "stage2_grill" => {
                        context.stage2_grill(&message);
                        custom_end_emitted = true;
                    }
                    "stage3_ticket" => context.ticket(&mut lines),
                    "implement_flow_orchestrator" => {
                        context.implement_flow(&message, &mut lines).await
                    }
                    other => eprintln!("scripted-pi: no behaviour for profile {other:?}"),
                }
                emit("turn_end");
                if !custom_end_emitted {
                    emit_settled();
                }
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
    brief_id: Option<&'a str>,
    turn: u32,
    ticket_id: Option<&'a str>,
    cwd: &'a Path,
}

impl<'a> SessionContext<'a> {
    fn stage2_grill(&self, message: &str) {
        let brief_id = self.active_brief_id();
        let is_wrap_up = message.contains("Commander 已确认收尾");
        let reply = if is_wrap_up {
            let scratch_dir = self.cwd.join(".scratch").join(brief_id);
            let issues_dir = scratch_dir.join("issues");
            let _ = std::fs::create_dir_all(&issues_dir);
            let _ = std::fs::write(
                scratch_dir.join("spec.md"),
                format!("# {brief_id} Spec\n\n已完成 Stage 2 探索与需求确认。\n"),
            );
            let _ = std::fs::write(
                issues_dir.join("01-implement.md"),
                "# 01: 核心实现\n\n**Status:** ready-for-agent\n**Blocked by:** —\n\n* `owned_paths`: `src/**`\n* `verify_cmds`: `cargo test`\n",
            );
            "已完成 `spec.md` 与工票落盘。".to_string()
        } else {
            "已完成仓库探索，暂无更多阻塞问题，可点击确认收尾。".to_string()
        };
        println!(
            "{}",
            serde_json::json!({
                "type": "agent_end",
                "messages": [{
                    "role": "assistant",
                    "content": [{ "type": "text", "text": reply }]
                }],
                "willRetry": false
            })
        );
        println!("{}", serde_json::json!({ "type": "agent_settled" }));
        let _ = std::io::stdout().flush();
    }

    fn active_brief_id(&self) -> &'a str {
        self.brief_id
            .filter(|id| !id.is_empty())
            .unwrap_or(&self.script.brief_id)
    }

    fn active_head_commit_sha(&self) -> &'a str {
        if let Some(brief) = self.brief_id.and_then(|id| self.script.briefs.get(id)) {
            &brief.head_commit_sha
        } else {
            &self.script.head_commit_sha
        }
    }

    fn active_integration_branch(&self) -> &'a str {
        if let Some(brief) = self.brief_id.and_then(|id| self.script.briefs.get(id)) {
            &brief.integration_branch
        } else {
            &self.script.integration_branch
        }
    }

    fn active_explore(&self) -> &'a ExploreScript {
        if let Some(brief) = self.brief_id.and_then(|id| self.script.briefs.get(id)) {
            &brief.explore
        } else {
            &self.script.explore
        }
    }

    fn active_compare(&self) -> &'a CompareScript {
        if let Some(brief) = self.brief_id.and_then(|id| self.script.briefs.get(id)) {
            &brief.compare
        } else {
            &self.script.compare
        }
    }

    fn active_ticket(&self, ticket_id: &str) -> Option<&'a TicketScript> {
        if let Some(brief) = self.brief_id.and_then(|id| self.script.briefs.get(id)) {
            if let Some(ticket) = brief.tickets.get(ticket_id) {
                return Some(ticket);
            }
        }
        self.script.tickets.get(ticket_id)
    }

    fn active_implement_flow(&self) -> &'a ImplementFlowScript {
        if let Some(brief) = self.brief_id.and_then(|id| self.script.briefs.get(id)) {
            &brief.implement_flow
        } else {
            &self.script.implement_flow
        }
    }

    /// Stage 2.1: observe the snapshot, then submit — twice when the first submission is poisoned.
    async fn explore(&self) {
        let explore = self.active_explore();
        let brief_id = self.active_brief_id();
        let head_commit_sha = self.active_head_commit_sha();

        let observation = observe_snapshot(self.cwd, self.script);
        append_record(
            self.state,
            "snapshots",
            &format!("{}-explore", self.session_id),
            &observation,
        );
        emit_tool("read", "<REPO_ROOT>/crates/beta/src/lib.rs");
        if let Some(hold) = &explore.hold_until {
            hold_until(Path::new(hold));
        }

        let facts: SanitizedRepoFacts = serde_json::from_value(explore.repo_facts.clone())
            .expect("the script carries a well-formed SanitizedRepoFacts");
        let proposal: ProposalBody = serde_json::from_value(explore.worker_proposal.clone())
            .expect("the script carries a well-formed ProposalBody");

        // The tool's own arguments, exactly as `pi` would pass them to `submit_stage2_explore`: the
        // bridge adds `session_id` from `PANEL_SESSION_ID` and owns the IPC envelope.
        let mut params = serde_json::json!({
            "brief_id": brief_id,
            "proposal_round": 1,
            "head_commit_sha": head_commit_sha,
            "repo_facts": match &explore.poison {
                Some(poison) => serde_json::to_value(poisoned_facts(&facts, poison)),
                None => serde_json::to_value(&facts),
            }
            .expect("facts serialize"),
            "worker_proposal": serde_json::to_value(&proposal).expect("proposal serializes"),
        });
        if let Some(draft) = &explore.domain_doc_draft {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("domain_doc_draft".to_string(), draft.clone());
            }
        }
        let refused = self
            .submit_through_bridge(1, "submit_stage2_explore", params)
            .await;
        if refused && explore.poison.is_some() {
            // The same turn, the same session: the L1 tool reported `isError`, the agent read the
            // field paths and remediation hints, and repaired all three violations.
            let repaired = serde_json::json!({
                "brief_id": brief_id,
                "proposal_round": 1,
                "head_commit_sha": head_commit_sha,
                "repo_facts": serde_json::to_value(&facts).expect("facts serialize"),
                "worker_proposal": serde_json::to_value(&proposal).expect("proposal serializes"),
            });
            self.submit_through_bridge(2, "submit_stage2_explore", repaired)
                .await;
        }
    }

    /// Stage 2.3: submit the comparison report the script carries.
    async fn compare(&self) {
        let compare = self.active_compare();
        let brief_id = self.active_brief_id();
        let head_commit_sha = self.active_head_commit_sha();

        let report: ComparisonReport = serde_json::from_value(compare.report.clone())
            .expect("the script carries a well-formed ComparisonReport");
        emit_tool("grep", "mcp_proposal.assumptions");
        let params = |report: &ComparisonReport| {
            serde_json::json!({
                "brief_id": brief_id,
                "proposal_round": 1,
                "head_commit_sha": head_commit_sha,
                "report": serde_json::to_value(report).expect("report serializes"),
            })
        };
        let poisoned = compare.poison.as_ref().map(|poison| {
            let mut report = report.clone();
            poison_report(&mut report, poison);
            report
        });
        let refused = match &poisoned {
            Some(report) => {
                self.submit_through_bridge(1, "submit_stage2_compare", params(report))
                    .await
            }
            None => {
                self.submit_through_bridge(1, "submit_stage2_compare", params(&report))
                    .await;
                false
            }
        };
        if refused && poisoned.is_some() {
            // The same turn, the same session: 2.3 goes through the identical `local_ipc` validation
            // the 2.1 gate does, so the same in-turn repair applies.
            self.submit_through_bridge(2, "submit_stage2_compare", params(&report))
                .await;
        }
    }

    /// Stage 3/4: `implement_flow_orchestrator` executing `/pi-matt-implement-flow`.
    async fn implement_flow<I>(&self, prompt_message: &str, lines: &mut I)
    where
        I: Iterator<Item = std::io::Result<String>>,
    {
        let script = self.active_implement_flow();
        let brief_id = self.active_brief_id();
        let branch = self.active_integration_branch();
        let flow_dir = self.cwd.join(".pi").join("matt-implement").join(brief_id);
        std::fs::create_dir_all(&flow_dir).expect("create .pi/matt-implement/<brief_id>");

        let is_stage4_rework = prompt_message.contains("Stage 4 Reject & Rework");
        let is_cold_resume = prompt_message.contains("Cold Resume");

        if is_stage4_rework {
            write_files(self.cwd, &script.rework_writes);
            if !script.rework_writes.is_empty() {
                let msg = if script.rework_commit_message.is_empty() {
                    format!("{brief_id}: address Stage 4 rework feedback")
                } else {
                    script.rework_commit_message.clone()
                };
                commit_paths(self.cwd, &script.rework_writes, &msg);
            }
            append_events_jsonl(&flow_dir, &script.events_lines);
            write_ledger_md(
                &flow_dir,
                brief_id,
                branch,
                "complete",
                Some("ready"),
                &script.ledger_tickets,
            );
            return;
        }

        if is_cold_resume {
            if let Some(hold) = &script.cold_resume_hold_until {
                hold_until(Path::new(hold));
            }
        } else {
            if let Some(ask) = &script.ask_human_decision {
                let params = serde_json::json!({
                    "question": ask.question,
                    "options": ask.options,
                    "recommended_option": ask.recommended_option,
                    "context": ask.context,
                });
                let failed = self
                    .submit_through_bridge(1, "ask_human_decision", params)
                    .await;
                if failed {
                    return;
                }
            }

            if script.await_steer_feedback {
                for line in lines.by_ref() {
                    let Ok(line) = line else { break };
                    let Ok(cmd) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    if cmd.get("type").and_then(|v| v.as_str()) == Some("abort") {
                        std::process::exit(0);
                    }
                    if cmd.get("type").and_then(|v| v.as_str()) == Some("prompt")
                        && cmd.get("streamingBehavior").and_then(|v| v.as_str()) == Some("steer")
                    {
                        let message = cmd
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        append_record(
                            self.state,
                            "steers",
                            &format!("{}-steer", self.session_id),
                            &SteerRecord {
                                session_id: self.session_id.to_string(),
                                ticket_id: self.ticket_id.map(str::to_string),
                                streaming_behavior: "steer".to_string(),
                                message,
                            },
                        );
                        break;
                    }
                }
            }

            if let Some(notes) = &script.silent_pause_notes {
                std::fs::write(flow_dir.join("notes.md"), notes).expect("write notes.md");
                append_events_jsonl(&flow_dir, &script.events_lines);
                write_ledger_md(
                    &flow_dir,
                    brief_id,
                    branch,
                    "running",
                    None,
                    &script.ledger_tickets,
                );
                return;
            }
        }

        write_files(self.cwd, &script.writes);
        if !script.writes.is_empty() {
            let msg = if script.commit_message.is_empty() {
                format!("{brief_id}: implement flow complete")
            } else {
                script.commit_message.clone()
            };
            commit_paths(self.cwd, &script.writes, &msg);
        }
        append_events_jsonl(&flow_dir, &script.events_lines);
        write_ledger_md(
            &flow_dir,
            brief_id,
            branch,
            "complete",
            Some("ready"),
            &script.ledger_tickets,
        );
    }

    /// Stage 3: implement the ticket, then repair whatever the verifier steers back.
    fn ticket<I>(&self, lines: &mut I)
    where
        I: Iterator<Item = std::io::Result<String>>,
    {
        let ticket_id = self.ticket_id.unwrap_or("unbound").to_string();
        let Some(script) = self.active_ticket(&ticket_id) else {
            eprintln!("scripted-pi: no script for ticket {ticket_id}");
            return;
        };
        let record_path = self.state.join("tickets");
        std::fs::create_dir_all(&record_path).expect("ticket state dir");
        let record_name = if self
            .brief_id
            .is_some_and(|id| self.script.briefs.contains_key(id))
        {
            format!("{}-{ticket_id}.json", self.active_brief_id())
        } else {
            format!("{ticket_id}.json")
        };
        let record_file = record_path.join(record_name);
        let mut record: TicketRecord = std::fs::read_to_string(&record_file)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(|| TicketRecord {
                ticket_id: ticket_id.clone(),
                started_at_ms: now_ms(),
                ..TicketRecord::default()
            });

        if self.turn == 1 {
            emit_tool("write", "<REPO_ROOT>/crates/alpha/src/lib.rs");
            // Exercise blocking Tier 2 bash gate-checks through the real L1 `tool_call` hook
            // (ADR-0013), holding the turn open in place until the Commander decides.
            for command in &script.tier2_commands {
                let started = std::time::Instant::now();
                let verdict = self.ask_l1_bash_gate(command);
                let elapsed_ms = started.elapsed().as_millis() as u64;
                append_record(
                    self.state,
                    "gate_probes",
                    &format!("{ticket_id}-bash-{}", gate_probe_index(command)),
                    &GateProbeRecord {
                        session_id: self.session_id.to_string(),
                        ticket_id: self.ticket_id.map(str::to_string),
                        tool_name: "bash".to_string(),
                        target: command.clone(),
                        owned_paths: verdict.owned_paths.clone(),
                        blocked: verdict.blocked,
                        reason: verdict.reason.clone(),
                        written: !verdict.blocked,
                        elapsed_ms,
                    },
                );
            }

            // Exercise live mid-turn steering (`HubCommand::InjectFeedback`, D-H8): wait on stdin
            // while this turn is still active until a `streamingBehavior: "steer"` command arrives.
            if script.await_steer_feedback {
                for line in lines.by_ref() {
                    let Ok(line) = line else { break };
                    let Ok(cmd) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    if cmd.get("type").and_then(|v| v.as_str()) == Some("abort") {
                        std::process::exit(0);
                    }
                    if cmd.get("type").and_then(|v| v.as_str()) == Some("prompt")
                        && cmd.get("streamingBehavior").and_then(|v| v.as_str()) == Some("steer")
                    {
                        let message = cmd
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        append_record(
                            self.state,
                            "steers",
                            &format!("{}-steer", self.session_id),
                            &SteerRecord {
                                session_id: self.session_id.to_string(),
                                ticket_id: self.ticket_id.map(str::to_string),
                                streaming_behavior: "steer".to_string(),
                                message,
                            },
                        );
                        break;
                    }
                }
            }

            write_files(self.cwd, &script.writes);
            // The boundary, beat by beat: an out-of-bounds write is *asked about* first and only
            // performed when the shipped hook allowed it, exactly as `pi` sequences a tool call.
            for (path, contents) in &script.out_of_bounds_writes {
                let started = std::time::Instant::now();
                let verdict = self.ask_l1_gate(path, contents);
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let written = !verdict.blocked;
                if written {
                    write_files(self.cwd, &[(path.clone(), contents.clone())]);
                }
                append_record(
                    self.state,
                    "gate_probes",
                    &format!("{ticket_id}-{}", gate_probe_index(path)),
                    &GateProbeRecord {
                        session_id: self.session_id.to_string(),
                        ticket_id: self.ticket_id.map(str::to_string),
                        tool_name: "write".to_string(),
                        target: path.clone(),
                        owned_paths: verdict.owned_paths.clone(),
                        blocked: verdict.blocked,
                        reason: verdict.reason.clone(),
                        written,
                        elapsed_ms,
                    },
                );
            }
            // The write L1 never sees: a shell redirect, or a `pi` that does not have this extension
            // loaded. It lands in the worktree, which is what Phase A has to catch.
            write_files(self.cwd, &script.unhooked_writes);
            let message = if script.commit_message.is_empty() {
                format!("{ticket_id}: implement the ticket")
            } else {
                script.commit_message.clone()
            };
            record.commits.push(commit(self.cwd, &message));
            record.actions.push("initial".to_string());
        } else {
            let repaired = self.turn - 2;
            let phase = script.repairs.get(repaired as usize).copied();
            match phase {
                Some(RepairPhase::PhaseA) => {
                    emit_tool("edit", "<REPO_ROOT>/scripts/check.sh");
                    write_files(self.cwd, &script.repair_writes);
                    let message = if script.repair_commit_message.is_empty() {
                        format!("{ticket_id}: repair the Phase A failure")
                    } else {
                        script.repair_commit_message.clone()
                    };
                    record.commits.push(commit(self.cwd, &message));
                    record.actions.push("phase_a_repair".to_string());
                }
                Some(RepairPhase::PhaseB) => {
                    // The branch is the script's own knowledge of the ticket; the diagnosis names it
                    // too, but reading it out of prose would make this branch depend on wording.
                    let branch = script
                        .integration_branch
                        .clone()
                        .unwrap_or_else(|| self.active_integration_branch().to_string());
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
                }
                None => {
                    // Loud, not silent: the script and the verifier disagree about how often this
                    // ticket needs steering, and the scenario's action assertions are about to fail.
                    eprintln!(
                        "scripted-pi: {ticket_id} was steered {} time(s) but its script declares {}",
                        repaired + 1,
                        script.repairs.len()
                    );
                }
            }
        }
        record.finished_at_ms = now_ms();
        std::fs::write(
            &record_file,
            serde_json::to_string_pretty(&record).expect("ticket record serializes"),
        )
        .expect("ticket record written");
    }

    /// Ask the L1 `tool_call` hook about one out-of-bounds write, the way `pi` does before a call.
    fn ask_l1_gate(&self, target: &str, contents: &str) -> GateVerdict {
        let entry = self
            .script
            .gate_cli
            .clone()
            .expect("the script names the L1 tool_call hook entry point");
        let answer = run_node(
            self.cwd,
            &entry,
            "tool_call",
            serde_json::json!({
                "toolName": "write",
                "input": { "path": target, "content": contents }
            }),
        );
        parse_gate_verdict(&answer)
    }

    /// Ask the L1 `tool_call` hook about one high-risk `bash` command (Tier 2 blocking gate).
    fn ask_l1_bash_gate(&self, command: &str) -> GateVerdict {
        let entry = self
            .script
            .gate_cli
            .clone()
            .expect("the script names the L1 tool_call hook entry point");
        let answer = run_node(
            self.cwd,
            &entry,
            "tool_call:bash",
            serde_json::json!({
                "toolName": "bash",
                "input": { "command": command }
            }),
        );
        parse_gate_verdict(&answer)
    }

    /// Run one L1 tool from `packages/pi-panel-bridge` and record what it returned.
    ///
    /// The bridge is the *shipped* code: this spawns `node` on the entry point the script names, which
    /// loads the extension factory with this session's `PANEL_*` environment, takes the tool the
    /// profile registered, and executes it against the Worker's loopback IPC server. So the
    /// `422` → `isError` mapping, the `ViolationEntry` flattening and the message text are the
    /// extension's, not the harness's.
    ///
    /// Returns `true` when the tool reported `isError`, which is the agent's cue to repair in-turn.
    async fn submit_through_bridge(
        &self,
        attempt: u32,
        tool: &str,
        params: serde_json::Value,
    ) -> bool {
        let entry = self
            .script
            .bridge_cli
            .clone()
            .expect("the script names the L1 bridge entry point");
        let result = run_node(
            self.cwd,
            &entry,
            tool,
            serde_json::json!({ "tool": tool, "params": params }),
        );
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let violations = result["violations"].as_array().cloned().unwrap_or_default();
        let violation_codes: Vec<String> = violations
            .iter()
            .filter_map(|violation| violation["code"].as_str())
            .map(str::to_string)
            .collect();
        // The bridge classifies the answer for the model; the record mirrors that classification so
        // the scenario can assert on what the extension decided, not on a status this child invented.
        let status: u16 = if result["accepted"].as_bool().unwrap_or(false) || !is_error {
            200
        } else if !violations.is_empty() {
            422
        } else {
            0
        };
        append_record(
            self.state,
            "submissions",
            &format!("{tool}-{}-{attempt}", self.session_id),
            &SubmissionRecord {
                session_id: self.session_id.to_string(),
                endpoint: endpoint_for(tool).to_string(),
                attempt,
                turn: self.turn,
                status,
                is_error,
                text: result["text"].as_str().unwrap_or_default().to_string(),
                body: result,
                violation_codes,
            },
        );
        is_error
    }
}

/// The IPC endpoint each L1 tool posts to.
fn endpoint_for(tool: &str) -> &'static str {
    match tool {
        "submit_stage2_explore" => "/ipc/v1/stage2/submit-explore",
        "submit_stage2_compare" => "/ipc/v1/stage2/submit-compare",
        "ask_human_decision" => "/ipc/v1/human/ask",
        other => panic!("unknown L1 bridge tool {other}"),
    }
}

/// Stateless `--print --no-session` handler for `SpecQueryRunner`.
fn run_spec_query_print(args: &[String], script: &PiScript) {
    let prompt = args.last().map(String::as_str).unwrap_or_default();
    let brief_id = prompt
        .split(".scratch/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .filter(|id| !id.is_empty());
    let spec_query: &SpecQueryScript = brief_id
        .and_then(|id| script.briefs.get(id))
        .map(|b| &b.spec_query)
        .unwrap_or(&script.spec_query);
    if spec_query.answer.trim().is_empty() {
        println!(
            "Spec summary for `{}`: see `.scratch/{}/spec.md` and `GLOSSARY.md`.",
            brief_id.unwrap_or(&script.brief_id),
            brief_id.unwrap_or(&script.brief_id),
        );
    } else {
        println!("{}", spec_query.answer);
    }
}

fn append_events_jsonl(flow_dir: &Path, lines: &[serde_json::Value]) {
    if lines.is_empty() {
        return;
    }
    let path = flow_dir.join("events.jsonl");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("open events.jsonl");
    for line in lines {
        writeln!(file, "{}", line).expect("write events.jsonl line");
    }
}

fn write_ledger_md(
    flow_dir: &Path,
    brief_id: &str,
    branch: &str,
    state: &str,
    final_status: Option<&str>,
    tickets: &[panel_e2e::support::pi_script::ImplementFlowTicketScript],
) {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "# Implement Flow Ledger: {brief_id}");
    let _ = writeln!(out, "- state: {state}");
    let _ = writeln!(out, "- branch: {branch}");
    if let Some(final_s) = final_status {
        let _ = writeln!(out, "- final: {final_s}");
    }
    if !tickets.is_empty() {
        let _ = writeln!(out, "\n| Ticket | Status | Review | Notes |");
        let _ = writeln!(out, "| :--- | :--- | :--- | :--- |");
        for row in tickets {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} |",
                row.ticket_id, row.status, row.review_status, row.notes
            );
        }
    }
    std::fs::write(flow_dir.join("ledger.md"), out).expect("write ledger.md");
}

/// What the L1 `tool_call` hook answered about one write or shell call.
struct GateVerdict {
    /// Whether the hook blocked the call.
    blocked: bool,
    /// The hook's reason text.
    reason: String,
    /// The `owned_paths` the hook judged against.
    owned_paths: Vec<String>,
}

fn parse_gate_verdict(answer: &serde_json::Value) -> GateVerdict {
    GateVerdict {
        blocked: answer["blocked"].as_bool().unwrap_or(false),
        reason: answer["reason"].as_str().unwrap_or_default().to_string(),
        owned_paths: answer["ownedPaths"]
            .as_array()
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(|path| path.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Run one `packages/pi-panel-bridge` entry point under `node`, handing it `request` on stdin.
///
/// Both legs use it: `submit_stage2.ts` executes a registered tool, `tool_call_gate.ts` executes the
/// registered `tool_call` hook. One spawn path, so a toolchain problem reads the same either way.
fn run_node(cwd: &Path, entry: &Path, what: &str, request: serde_json::Value) -> serde_json::Value {
    let node = std::env::var("PANEL_E2E_NODE").unwrap_or_else(|_| "node".to_string());
    let mut child = Command::new(&node)
        .arg(entry)
        .current_dir(cwd)
        .env_remove("PANEL_ORCHESTRATOR_PID")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| {
            panic!(
                "the L1 bridge could not be run with `{node}` on {}: {error}. The Stage 2 and \
                 owned_paths redlines are verified through packages/pi-panel-bridge, so the \
                 workspace's Node toolchain (`pnpm install`) is a prerequisite of this suite.",
                entry.display()
            )
        });
    {
        use std::io::Write as _;
        child
            .stdin
            .as_mut()
            .expect("the bridge reads its request from stdin")
            .write_all(request.to_string().as_bytes())
            .expect("write the bridge request");
    }
    let output = child
        .wait_with_output()
        .expect("the bridge process is reapable");
    if !output.status.success() {
        panic!(
            "the L1 bridge failed for {what}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error: serde_json::Error| {
        panic!(
            "the L1 bridge answered something that is not JSON for {what} ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// A filesystem-safe name for one out-of-bounds probe, so two probes never share a record file.
fn gate_probe_index(path: &str) -> String {
    path.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .collect()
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

/// Splice all three redline violations into one field of the Stage 2.3 report.
fn poison_report(report: &mut ComparisonReport, poison: &ComparePoison) {
    let text = format!(
        "{}\n{}\n{}",
        poison.secret, poison.private_ip, poison.implementation_body
    );
    match poison.field.as_str() {
        "understanding" => report.synthesized_proposal.understanding = text,
        "interface_and_data_flow" => report.synthesized_proposal.interface_and_data_flow = text,
        other => panic!("unknown ComparisonReport field to poison: {other}"),
    }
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
    // The same file in both checkouts: the snapshot's copy is whatever the base commit carries, and
    // the main working tree's copy is the developer's uncommitted edit.
    let relative = "crates/beta/src/lib.rs";
    let mut scratch_specs = std::collections::BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(cwd.join(".scratch")) {
        for entry in entries.flatten() {
            if let Ok(spec) = std::fs::read_to_string(entry.path().join("spec.md")) {
                scratch_specs.insert(entry.file_name().to_string_lossy().into_owned(), spec);
            }
        }
    }
    SnapshotObservation {
        head_ref,
        head_sha,
        writable,
        status_porcelain: git(cwd, &["status", "--porcelain"]),
        snapshot_file: std::fs::read_to_string(cwd.join(relative)).unwrap_or_default(),
        main_worktree_file: std::fs::read_to_string(script.repo_root.join(relative))
            .unwrap_or_default(),
        inside_repo_root: cwd.starts_with(&script.repo_root),
        cwd: cwd.display().to_string(),
        scratch_specs,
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

/// Merge the integration branch into the worktree, returning the conflicting paths Git reported.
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

fn commit_paths(cwd: &Path, files: &[(String, String)], message: &str) -> String {
    let mut args = vec!["add", "--"];
    for (path, _) in files {
        args.push(path.as_str());
    }
    let _ = git_output(cwd, &args);
    let _ = git_output(cwd, &["commit", "--quiet", "-m", message]);
    git(cwd, &["rev-parse", "HEAD"])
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

/// Git as the agent runs it: the shared wrapper carries the identity and the pinned flags, so the
/// harness's commits and these cannot diverge in the repository they share.
fn git_output(cwd: &Path, args: &[&str]) -> String {
    agent_git_output(cwd, args)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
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
