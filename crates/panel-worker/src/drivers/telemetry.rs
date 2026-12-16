//! Typed telemetry parsed from a managed agent's `stdout` JSONL stream.
//!
//! For a managed session this stream is the **single authoritative lifecycle source**: the L1
//! `pi-panel-bridge` extension stays silent whenever `PANEL_SESSION_ID` is set, precisely so a
//! session cannot be reported twice and double-counted. Everything downstream (Fleet Monitor,
//! `AgentRunState` transitions, Phase A timing) is derived from [`AgentTelemetryEvent`].
//!
//! `pi` also streams `message_update` deltas, queue changes, and compaction events. None of them
//! belong in the control plane's state machine, so they are dropped here rather than forwarded.
//!
//! # No sequence numbers here
//!
//! These events are not sequenced. `docs/architecture.md` describes the L2 stream as carrying a
//! monotonic `seq_id`, but that number is assigned by `panel-protocol`'s `WorkerEventEnvelope` at
//! the Hub-upload boundary, together with the event's `worker_id` and `emitted_at_ms`. The driver
//! deliberately does not invent a second sequence: its events are consumed in stream order, and a
//! sampled subset later becomes an envelope.

use serde_json::Value;

/// One lifecycle event from a managed session.
///
/// Records this driver does not model (`message_start`, `message_update`, `turn_start`,
/// `turn_end`, …) produce no event at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTelemetryEvent {
    /// The session started a low-level run (`agent_start`).
    ///
    /// A new run also re-opens the session: an `agent_end` seen earlier no longer means the
    /// session is finished.
    SessionStarted {
        /// The `PANEL_SESSION_ID` the record was attributed to.
        session_id: String,
    },
    /// A tool execution began (`tool_execution_start`).
    ToolExecutionStart {
        /// The session the tool ran in.
        session_id: String,
        /// The provider's tool-call id, which correlates start with end.
        tool_call_id: String,
        /// The tool name, e.g. `read`.
        tool_name: String,
        /// The tool arguments as the agent sent them.
        args: Value,
    },
    /// A tool execution finished (`tool_execution_end`).
    ToolExecutionEnd {
        /// The session the tool ran in.
        session_id: String,
        /// The provider's tool-call id.
        tool_call_id: String,
        /// The tool name, e.g. `read`.
        tool_name: String,
        /// True when the tool itself reported a failure result.
        is_error: bool,
    },
    /// One assistant turn and its tool calls finished (`turn_end`).
    TurnCompleted {
        /// The session the turn ran in.
        session_id: String,
        /// How many tool results the turn produced.
        tool_result_count: usize,
    },
    /// `pi` **rejected** a command (`{"type": "response", "success": false, "error": "…"}`).
    ///
    /// This is the one telemetry event that is about the driver's own channel rather than the
    /// agent's run: a rejected `prompt` means the run never started, so a supervisor that waits for
    /// `agent_start` waits forever. It is surfaced immediately, carrying `pi`'s own message, so the
    /// caller can fail the turn (or retry with `streamingBehavior`) instead of hitting a timeout.
    CommandRejected {
        /// The session the rejection belongs to.
        session_id: String,
        /// The `id` of the command record `pi` rejected, when it echoed one.
        command_id: Option<String>,
        /// `pi`'s own error message, verbatim.
        error: String,
    },
    /// The session's run ended (`agent_end`).
    ///
    /// Under RPC an `agent_end` only closes the **current run**: the `pi` process itself stays
    /// alive and can open a new run (a native wake, a steered prompt) at any time. It must never be
    /// read as "the process exited" — that is [`AgentTelemetryEvent::ProcessExited`]'s job, and
    /// "the agent will not act again this turn" is [`AgentTelemetryEvent::SessionSettled`]'s.
    /// Stage 2 grill / explore-compare runners still consume this event unchanged.
    SessionEnded {
        /// The session that ended.
        session_id: String,
        /// True when `pi` said it intends to retry the run automatically.
        will_retry: bool,
        /// Final visible assistant Markdown message extracted from `agent_end` (or `turn_end` fallback).
        last_assistant_message: Option<String>,
    },
    /// The run settled (`agent_settled`): `pi` finished the turn's final flush and will not act
    /// again until something wakes it.
    ///
    /// This is the event a "the agent stopped talking" decision should key on. Unlike
    /// [`AgentTelemetryEvent::SessionEnded`] it says nothing about run bookkeeping, and unlike
    /// [`AgentTelemetryEvent::ProcessExited`] it does not mean the process is gone — a supervisor
    /// keeping a hosted session alive must wait for a native wake instead of tearing down here.
    SessionSettled {
        /// The session that settled.
        session_id: String,
        /// True when the run settled because it was aborted rather than finished normally.
        aborted: bool,
    },
    /// The `pi` process exited: its `stdout` closed, so no further run can ever start.
    ///
    /// Emitted by the driver itself (never parsed from a line) after any
    /// [`AgentTelemetryEvent::SessionEnded`] synthesis, exactly once per session. Only this event
    /// justifies treating a hosted session as dead and pivoting to a cold-resume path.
    ProcessExited {
        /// The session whose process exited.
        session_id: String,
    },
}

impl AgentTelemetryEvent {
    /// The session this event belongs to.
    pub fn session_id(&self) -> &str {
        match self {
            AgentTelemetryEvent::SessionStarted { session_id }
            | AgentTelemetryEvent::ToolExecutionStart { session_id, .. }
            | AgentTelemetryEvent::ToolExecutionEnd { session_id, .. }
            | AgentTelemetryEvent::TurnCompleted { session_id, .. }
            | AgentTelemetryEvent::CommandRejected { session_id, .. }
            | AgentTelemetryEvent::SessionEnded { session_id, .. }
            | AgentTelemetryEvent::SessionSettled { session_id, .. }
            | AgentTelemetryEvent::ProcessExited { session_id } => session_id,
        }
    }
}

/// Parse one `stdout` line into a telemetry event, attributing it to `session_id`.
///
/// Returns `None` for lines this driver does not model, for malformed JSON, and for records
/// missing the fields an event needs. Stdout is reserved for protocol records, but tolerating a
/// stray line is safer than killing a session because one record was unreadable.
pub fn parse_stdout_line(session_id: &str, line: &str) -> Option<AgentTelemetryEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let record: Value = serde_json::from_str(trimmed).ok()?;
    let record_type = record.get("type")?.as_str()?;

    match record_type {
        "agent_start" => Some(AgentTelemetryEvent::SessionStarted {
            session_id: session_id.to_owned(),
        }),
        "tool_execution_start" => Some(AgentTelemetryEvent::ToolExecutionStart {
            session_id: session_id.to_owned(),
            tool_call_id: string_field(&record, "toolCallId")?,
            tool_name: string_field(&record, "toolName")?,
            args: record.get("args").cloned().unwrap_or(Value::Null),
        }),
        "tool_execution_end" => Some(AgentTelemetryEvent::ToolExecutionEnd {
            session_id: session_id.to_owned(),
            tool_call_id: string_field(&record, "toolCallId")?,
            tool_name: string_field(&record, "toolName")?,
            is_error: record
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "turn_end" => Some(AgentTelemetryEvent::TurnCompleted {
            session_id: session_id.to_owned(),
            tool_result_count: record
                .get("toolResults")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        }),
        // A `response` closes the loop on one command record. Only a *rejection* is actionable:
        // `success: true` carries nothing this driver does not already see on the run's own events.
        "response" => {
            if record
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                return None;
            }
            Some(AgentTelemetryEvent::CommandRejected {
                session_id: session_id.to_owned(),
                command_id: string_field(&record, "id"),
                error: string_field(&record, "error")
                    .unwrap_or_else(|| "pi rejected the command without a message".to_string()),
            })
        }
        "agent_settled" => Some(AgentTelemetryEvent::SessionSettled {
            session_id: session_id.to_owned(),
            aborted: record
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "agent_end" => Some(AgentTelemetryEvent::SessionEnded {
            session_id: session_id.to_owned(),
            will_retry: record
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            last_assistant_message: record
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|msgs| extract_last_assistant_message_from_messages(msgs)),
        }),
        _ => None,
    }
}

/// Fallback extractor for `turn_end` records when `agent_end` omits `messages`.
pub fn extract_turn_end_assistant_message(line: &str) -> Option<String> {
    let record: Value = serde_json::from_str(line.trim()).ok()?;
    if record.get("type")?.as_str()? != "turn_end" {
        return None;
    }
    extract_assistant_message_text(record.get("message")?)
}

/// Parse a **successful** RPC `response` record into its correlation id and payload.
///
/// `pi` answers one command record with `{"type":"response","id":…,"success":…}`. A successful
/// response is channel traffic, not run telemetry: it produces no [`AgentTelemetryEvent`] and
/// instead is handed to whoever is still waiting on the command, keyed by the echoed `id`.
/// Rejections stay on the telemetry path as [`AgentTelemetryEvent::CommandRejected`] via
/// [`parse_stdout_line`].
pub fn parse_success_response(line: &str) -> Option<(String, Value)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let record: Value = serde_json::from_str(trimmed).ok()?;
    if record.get("type")?.as_str()? != "response" {
        return None;
    }
    if record.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let id = record.get("id")?.as_str()?.to_owned();
    Some((id, record.get("data").cloned().unwrap_or(Value::Null)))
}

fn extract_last_assistant_message_from_messages(messages: &[Value]) -> Option<String> {
    for msg in messages.iter().rev() {
        if let Some(text) = extract_assistant_message_text(msg) {
            return Some(text);
        }
    }
    None
}

fn extract_assistant_message_text(msg: &Value) -> Option<String> {
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let content = msg.get("content")?;
    if let Some(raw) = content.as_str() {
        let trimmed = raw.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let blocks = content.as_array()?;
    let mut parts = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn string_field(record: &Value, field: &str) -> Option<String> {
    record.get(field)?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SESSION: &str = "sess-42";

    #[test]
    fn agent_start_becomes_session_started() {
        assert_eq!(
            parse_stdout_line(SESSION, r#"{"type":"agent_start"}"#),
            Some(AgentTelemetryEvent::SessionStarted {
                session_id: SESSION.to_owned()
            })
        );
    }

    #[test]
    fn tool_execution_records_keep_call_id_tool_name_and_args() {
        let start = parse_stdout_line(
            SESSION,
            r#"{"type":"tool_execution_start","toolCallId":"call-1","toolName":"read","args":{"path":"src/lib.rs"}}"#,
        )
        .expect("start event");
        assert_eq!(
            start,
            AgentTelemetryEvent::ToolExecutionStart {
                session_id: SESSION.to_owned(),
                tool_call_id: "call-1".to_owned(),
                tool_name: "read".to_owned(),
                args: json!({"path": "src/lib.rs"}),
            }
        );

        let end = parse_stdout_line(
            SESSION,
            r#"{"type":"tool_execution_end","toolCallId":"call-1","toolName":"read","result":{"content":[]},"isError":true}"#,
        )
        .expect("end event");
        assert_eq!(
            end,
            AgentTelemetryEvent::ToolExecutionEnd {
                session_id: SESSION.to_owned(),
                tool_call_id: "call-1".to_owned(),
                tool_name: "read".to_owned(),
                is_error: true,
            }
        );
        assert_eq!(end.session_id(), SESSION);
    }

    #[test]
    fn turn_end_becomes_turn_completed_with_the_tool_result_count() {
        let event = parse_stdout_line(
            SESSION,
            r#"{"type":"turn_end","message":{"role":"assistant","content":[]},"toolResults":[{"toolCallId":"call-1"},{"toolCallId":"call-2"}]}"#,
        )
        .expect("turn event");
        assert_eq!(
            event,
            AgentTelemetryEvent::TurnCompleted {
                session_id: SESSION.to_owned(),
                tool_result_count: 2,
            }
        );
    }

    #[test]
    fn agent_end_becomes_session_ended_and_carries_the_retry_flag() {
        assert_eq!(
            parse_stdout_line(
                SESSION,
                r#"{"type":"agent_end","messages":[],"willRetry":true}"#
            ),
            Some(AgentTelemetryEvent::SessionEnded {
                session_id: SESSION.to_owned(),
                will_retry: true,
                last_assistant_message: None,
            })
        );
    }

    #[test]
    fn agent_end_extracts_last_assistant_text_ignoring_thinking_and_tool_calls() {
        let line = json!({
            "type": "agent_end",
            "willRetry": false,
            "messages": [
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "secret"},
                        {"type": "toolCall", "id": "t1", "name": "bash", "arguments": {}},
                        {"type": "text", "text": "第一段说明"},
                        {"type": "text", "text": "第二段提问？"}
                    ]
                }
            ]
        })
        .to_string();
        assert_eq!(
            parse_stdout_line(SESSION, &line),
            Some(AgentTelemetryEvent::SessionEnded {
                session_id: SESSION.to_owned(),
                will_retry: false,
                last_assistant_message: Some("第一段说明\n第二段提问？".to_string()),
            })
        );
    }

    /// A rejected `prompt` is the failure that used to hang a session for its whole timeout: `pi`
    /// answers `{"type":"response","success":false,…}` and never emits `agent_start`.
    #[test]
    fn a_rejected_command_becomes_an_actionable_error_event() {
        let event = parse_stdout_line(
            SESSION,
            r#"{"type":"response","id":"cmd-1","command":"prompt","success":false,"error":"Agent is already processing. Specify streamingBehavior."}"#,
        )
        .expect("a rejection is telemetry the caller has to see");
        assert_eq!(
            event,
            AgentTelemetryEvent::CommandRejected {
                session_id: SESSION.to_owned(),
                command_id: Some("cmd-1".to_owned()),
                error: "Agent is already processing. Specify streamingBehavior.".to_owned(),
            }
        );
        assert_eq!(event.session_id(), SESSION);

        // A successful response says nothing the run's own events do not already say.
        assert_eq!(
            parse_stdout_line(
                SESSION,
                r#"{"type":"response","id":"cmd-1","command":"prompt","success":true}"#
            ),
            None
        );
        // Even without a message the rejection is reported, so the turn cannot wait it out.
        assert!(matches!(
            parse_stdout_line(SESSION, r#"{"type":"response","success":false}"#),
            Some(AgentTelemetryEvent::CommandRejected { error, .. }) if !error.is_empty()
        ));
    }

    /// `agent_settled` closes the run's flush; under RPC it is the "the agent will not act again
    /// this turn" signal, distinct from `agent_end` (run bookkeeping) and from process exit.
    #[test]
    fn agent_settled_becomes_session_settled_with_the_abort_flag() {
        let settled = parse_stdout_line(SESSION, r#"{"type":"agent_settled"}"#)
            .expect("a settle is telemetry the caller has to see");
        assert_eq!(
            settled,
            AgentTelemetryEvent::SessionSettled {
                session_id: SESSION.to_owned(),
                aborted: false,
            }
        );
        assert_eq!(settled.session_id(), SESSION);

        assert_eq!(
            parse_stdout_line(SESSION, r#"{"type":"agent_settled","aborted":true}"#),
            Some(AgentTelemetryEvent::SessionSettled {
                session_id: SESSION.to_owned(),
                aborted: true,
            })
        );

        // `ProcessExited` is driver-synthesised on stdout close, never parsed from a line.
        assert_eq!(
            parse_stdout_line(SESSION, r#"{"type":"process_exited"}"#),
            None
        );
    }

    /// A successful `response` is the command channel's own traffic: it must be deliverable to the
    /// pending command's waiter (id + payload) without ever becoming run telemetry.
    #[test]
    fn successful_responses_parse_into_id_and_payload_but_not_telemetry() {
        let line = r#"{"type":"response","id":"cmd-3","success":true,"data":{"sessionFile":"/tmp/s.jsonl","sessionId":"uuid"}}"#;
        assert_eq!(
            parse_stdout_line(SESSION, line),
            None,
            "a successful response is not run telemetry"
        );
        assert_eq!(
            parse_success_response(line),
            Some((
                "cmd-3".to_owned(),
                json!({"sessionFile": "/tmp/s.jsonl", "sessionId": "uuid"})
            ))
        );

        // A missing `data` is not a parse failure; the caller sees an explicit null.
        assert_eq!(
            parse_success_response(r#"{"type":"response","id":"cmd-4","success":true}"#),
            Some(("cmd-4".to_owned(), Value::Null))
        );

        for line in [
            // Only success parses here: a rejection stays on the telemetry path.
            r#"{"type":"response","id":"cmd-5","success":false,"error":"no"}"#,
            // The id has to be a string the caller can correlate with.
            r#"{"type":"response","id":7,"success":true}"#,
            r#"{"type":"response","success":true}"#,
            // Not a response at all.
            r#"{"type":"agent_end"}"#,
            "not json",
            "",
        ] {
            assert_eq!(parse_success_response(line), None, "line: {line}");
        }
    }

    #[test]
    fn unmodelled_and_malformed_records_are_dropped_rather_than_guessed() {
        for line in [
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hi"}}"#,
            r#"{"type":"turn_start"}"#,
            r#"{"type":"tool_execution_start","toolName":"read"}"#,
            "not json at all",
            "",
        ] {
            assert_eq!(parse_stdout_line(SESSION, line), None, "line: {line}");
        }
    }
}
