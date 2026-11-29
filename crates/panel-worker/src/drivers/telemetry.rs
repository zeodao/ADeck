//! Typed telemetry parsed from a managed agent's `stdout` JSONL stream.
//!
//! For a managed session this stream is the **single authoritative lifecycle source**: the L1
//! `pi-panel-bridge` extension stays silent whenever `PANEL_SESSION_ID` is set, precisely so a
//! session cannot be reported twice and double-counted. Everything downstream (Fleet Monitor,
//! `AgentRunState` transitions, Phase A timing) is derived from [`AgentTelemetryEvent`].
//!
//! `pi` also streams `message_update` deltas, queue changes, and compaction events. None of them
//! belong in the control plane's state machine, so they are dropped here rather than forwarded.

use panel_protocol::AgentRunState;
use serde_json::Value;

/// One lifecycle event from a managed session.
///
/// Records this driver does not model (`message_start`, `message_update`, `turn_start`,
/// `agent_settled`, …) produce no event at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTelemetryEvent {
    /// The session started a low-level run (`agent_start`).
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
    /// The session's low-level run ended (`agent_end`).
    SessionEnded {
        /// The session that ended.
        session_id: String,
        /// True when `pi` intends to retry the run automatically.
        will_retry: bool,
    },
}

impl AgentTelemetryEvent {
    /// The wire-ish name of this event, for logs and dedup keys.
    pub fn kind(&self) -> &'static str {
        match self {
            AgentTelemetryEvent::SessionStarted { .. } => "session_started",
            AgentTelemetryEvent::ToolExecutionStart { .. } => "tool_execution_start",
            AgentTelemetryEvent::ToolExecutionEnd { .. } => "tool_execution_end",
            AgentTelemetryEvent::TurnCompleted { .. } => "turn_completed",
            AgentTelemetryEvent::SessionEnded { .. } => "session_ended",
        }
    }

    /// The session this event belongs to.
    pub fn session_id(&self) -> &str {
        match self {
            AgentTelemetryEvent::SessionStarted { session_id }
            | AgentTelemetryEvent::ToolExecutionStart { session_id, .. }
            | AgentTelemetryEvent::ToolExecutionEnd { session_id, .. }
            | AgentTelemetryEvent::TurnCompleted { session_id, .. }
            | AgentTelemetryEvent::SessionEnded { session_id, .. } => session_id,
        }
    }

    /// The run state this event implies, for the protocol's agent state machine.
    ///
    /// A session that has only been observed working is `Running`; an ended run that `pi` will not
    /// retry is `Completed`. Retries and failures are decided by the supervisor, not guessed here.
    pub fn run_state(&self) -> AgentRunState {
        match self {
            AgentTelemetryEvent::SessionEnded {
                will_retry: false, ..
            } => AgentRunState::Completed,
            AgentTelemetryEvent::SessionEnded {
                will_retry: true, ..
            }
            | AgentTelemetryEvent::SessionStarted { .. }
            | AgentTelemetryEvent::ToolExecutionStart { .. }
            | AgentTelemetryEvent::ToolExecutionEnd { .. }
            | AgentTelemetryEvent::TurnCompleted { .. } => AgentRunState::Running,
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
        "agent_end" => Some(AgentTelemetryEvent::SessionEnded {
            session_id: session_id.to_owned(),
            will_retry: record
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        _ => None,
    }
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
        let event = parse_stdout_line(
            SESSION,
            r#"{"type":"agent_end","messages":[],"willRetry":true}"#,
        )
        .expect("end event");
        assert_eq!(
            event,
            AgentTelemetryEvent::SessionEnded {
                session_id: SESSION.to_owned(),
                will_retry: true,
            }
        );
        assert_eq!(event.run_state(), AgentRunState::Running);
        assert_eq!(
            AgentTelemetryEvent::SessionEnded {
                session_id: SESSION.to_owned(),
                will_retry: false,
            }
            .run_state(),
            AgentRunState::Completed
        );
    }

    #[test]
    fn unmodelled_and_malformed_records_are_dropped_rather_than_guessed() {
        for line in [
            r#"{"type":"agent_settled"}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hi"}}"#,
            r#"{"type":"turn_start"}"#,
            r#"{"type":"tool_execution_start","toolName":"read"}"#,
            "not json at all",
            "",
        ] {
            assert_eq!(parse_stdout_line(SESSION, line), None, "line: {line}");
        }
    }

    #[test]
    fn event_kinds_are_stable_names() {
        assert_eq!(
            AgentTelemetryEvent::SessionStarted {
                session_id: SESSION.to_owned()
            }
            .kind(),
            "session_started"
        );
        assert_eq!(
            AgentTelemetryEvent::TurnCompleted {
                session_id: SESSION.to_owned(),
                tool_result_count: 0
            }
            .session_id(),
            SESSION
        );
        assert_eq!(
            AgentTelemetryEvent::SessionStarted {
                session_id: SESSION.to_owned()
            }
            .run_state(),
            AgentRunState::Running
        );
    }
}
