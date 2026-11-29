//! Commands written to a `pi --mode rpc` child on `stdin`.
//!
//! `pi`'s RPC mode accepts one JSON object per line and answers on `stdout`; the shapes below are
//! the subset `panel-worker` needs. Records are internally tagged (`{"type": …}`) to match the
//! protocol, and every record carries an `id` the agent echoes on its `response`, so a caller can
//! correlate a command with its acknowledgement.
//!
//! ```text
//! prompt  {"id":"cmd-1","type":"prompt","message":"…"}
//! feedback{"id":"cmd-2","type":"prompt","message":"…","streamingBehavior":"steer"}
//! abort   {"id":"cmd-3","type":"abort"}
//! ```

use serde::{Deserialize, Serialize};

/// How `pi` should treat a prompt that arrives while it is already streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamingBehavior {
    /// Deliver the message once the current turn's tool calls finish, before the next model call.
    Steer,
    /// Deliver the message only after the agent stops.
    FollowUp,
}

/// One RPC command record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcCommand {
    /// Start or continue the agent's work.
    Prompt {
        /// Correlation id, echoed on the child's `response`.
        id: String,
        /// The message text.
        message: String,
        /// Present only when the message must not be rejected for arriving mid-stream.
        #[serde(
            rename = "streamingBehavior",
            skip_serializing_if = "Option::is_none",
            default
        )]
        streaming_behavior: Option<StreamingBehavior>,
    },
    /// Ask the agent to abort its current operation and become idle.
    Abort {
        /// Correlation id, echoed on the child's `response`.
        id: String,
    },
}

impl RpcCommand {
    /// A plain prompt, valid while the agent is idle.
    pub fn prompt(id: impl Into<String>, message: impl Into<String>) -> Self {
        RpcCommand::Prompt {
            id: id.into(),
            message: message.into(),
            streaming_behavior: None,
        }
    }

    /// A prompt steered into a possibly-running agent, used to feed verification failures back.
    ///
    /// `steer` is used rather than a plain prompt because a Phase A or Phase B retry is injected
    /// while the session may still be finishing its turn; a plain prompt would be rejected as
    /// out-of-band streaming traffic. When the session is already idle, `pi` simply starts a run.
    pub fn feedback(id: impl Into<String>, message: impl Into<String>) -> Self {
        RpcCommand::Prompt {
            id: id.into(),
            message: message.into(),
            streaming_behavior: Some(StreamingBehavior::Steer),
        }
    }

    /// A graceful abort request.
    pub fn abort(id: impl Into<String>) -> Self {
        RpcCommand::Abort { id: id.into() }
    }

    /// The correlation id this record was sent under.
    pub fn id(&self) -> &str {
        match self {
            RpcCommand::Prompt { id, .. } | RpcCommand::Abort { id } => id,
        }
    }

    /// This record as one JSONL frame: a single JSON object terminated by `\n`.
    pub fn to_jsonl(&self) -> Result<String, serde_json::Error> {
        let mut frame = serde_json::to_string(self)?;
        frame.push('\n');
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn prompt_is_one_compact_json_object_without_streaming_behavior() {
        let frame = RpcCommand::prompt("cmd-1", "explore the repo")
            .to_jsonl()
            .expect("encode");
        assert!(frame.ends_with('\n'), "JSONL frames end with a newline");
        assert_eq!(frame.matches('\n').count(), 1, "one record per frame");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(frame.trim_end()).expect("json"),
            json!({"id": "cmd-1", "type": "prompt", "message": "explore the repo"})
        );
    }

    #[test]
    fn feedback_steers_into_a_running_turn() {
        let command = RpcCommand::feedback("cmd-2", "Phase A failed: cargo test drivers");
        assert_eq!(
            serde_json::to_value(&command).expect("json"),
            json!({
                "id": "cmd-2",
                "type": "prompt",
                "message": "Phase A failed: cargo test drivers",
                "streamingBehavior": "steer"
            })
        );
    }

    #[test]
    fn abort_is_a_bare_abort_record() {
        let command = RpcCommand::abort("cmd-3");
        assert_eq!(command.id(), "cmd-3");
        assert_eq!(
            serde_json::to_value(&command).expect("json"),
            json!({"id": "cmd-3", "type": "abort"})
        );
    }
}
