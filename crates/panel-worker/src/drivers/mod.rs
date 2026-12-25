//! The L2 managed agent driver layer.
//!
//! `panel-worker` never polls Git to guess what an agent is doing. It spawns the agent itself, so
//! it owns two deterministic channels instead: JSONL commands on the child's `stdin` and the
//! child's JSONL event stream on `stdout`. This module is the seat of that contract.
//!
//! # Layering
//!
//! * [`AgentDriver`] — the seam `panel-worker`'s scheduler compiles against. It is generic on
//!   purpose: `PiDriver` is the first implementation, not the only possible one.
//! * [`ManagedAgentSession`] — the handle to one live session: inject prompts, inject verification
//!   feedback into a warm session, abort, and subscribe to telemetry.
//! * [`AgentSessionProfile`] — the role the session is spawned for. The profile decides the
//!   process-level tool allowlist and the `PANEL_PROFILE` / `PANEL_OWNED_PATHS` the L1 bridge reads.
//! * [`AgentTelemetryEvent`] — the typed form of the child's `stdout` events.
//!
//! # Managed vs unmanaged
//!
//! A session spawned here always carries `PANEL_SESSION_ID`, which is exactly the signal the L1
//! `pi-panel-bridge` extension uses to suppress its own lifecycle reporting. Two reporters for one
//! session would race, so this driver is the only one.
//!
//! # Abort and drops
//!
//! Every child is spawned as the leader of its own OS process group (Unix), so
//! `ManagedAgentSession::abort` and `Drop` can kill the whole group. A `pi` session that spawned
//! helper processes must not be able to outlive its supervisor.

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::broadcast;

pub mod pi;
// The process-group helper is shared with `solution-mcp` through `panel-process`: one copy, so the
// two supervisors cannot drift and the platform-specific parts are reviewed once.
pub use panel_process::process_group;
pub mod profile;
pub mod rpc;
pub mod telemetry;

pub use pi::PiDriver;
pub use profile::AgentSessionProfile;
pub use telemetry::AgentTelemetryEvent;

/// The identity a managed `pi` session reports about itself, from `get_state`.
///
/// pi-subagents lifecycle artifacts (`<runId>/status.json`) name the owning session either by its
/// `sessionFile` path or by its bare `sessionId` UUID; a hosted-session supervisor has to match
/// **both** forms ([`PiSessionIdentity::candidates`]). The `get_state` payload may carry either or
/// both, so neither field is guaranteed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PiSessionIdentity {
    /// The session's `sessionFile` path, when `pi` reported one.
    pub session_file: Option<String>,
    /// The session's bare UUID, when `pi` reported one.
    pub session_id: Option<String>,
}

impl PiSessionIdentity {
    /// Parse the payload of a successful `get_state` response.
    ///
    /// Returns `None` when the payload names neither form: an identity that could match nothing is
    /// not an identity.
    pub fn from_get_state_data(data: &Value) -> Option<Self> {
        let session_file = non_empty_string_field(data, "sessionFile");
        let session_id = non_empty_string_field(data, "sessionId");
        if session_file.is_none() && session_id.is_none() {
            return None;
        }
        Some(Self {
            session_file,
            session_id,
        })
    }

    /// The distinct, non-empty identity strings lifecycle artifacts may be matched against:
    /// the `sessionFile` path and the bare `sessionId`, in that order, deduplicated when `pi`
    /// reports the same string for both.
    pub fn candidates(&self) -> Vec<String> {
        let mut candidates = Vec::with_capacity(2);
        for candidate in [&self.session_file, &self.session_id].into_iter().flatten() {
            if !candidate.is_empty() && !candidates.contains(candidate) {
                candidates.push(candidate.clone());
            }
        }
        candidates
    }
}

fn non_empty_string_field(record: &Value, field: &str) -> Option<String> {
    record
        .get(field)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// One `pi` `stderr` line, forwarded instead of discarded.
///
/// `stderr` is diagnostics rather than protocol, but silently dropping it hides exactly the failures
/// (a rejected prompt, a missing extension, an authentication error) a supervisor needs to see. Every
/// line is echoed to this process's `stderr` — that half is always reachable, with or without a
/// subscriber — and broadcast on [`ManagedAgentSession::subscribe_diagnostics`] for the daemon log and
/// the Fleet Monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDiagnostic {
    /// The session whose child wrote the line.
    pub session_id: String,
    /// The line, verbatim, without its trailing newline.
    pub line: String,
}

/// Everything a driver needs to spawn one managed session.
///
/// The IPC coordinates are handed to the child through `PANEL_IPC_URL` / `PANEL_IPC_TOKEN`, which
/// is how the L1 `pi-panel-bridge` extension reaches the Worker's loopback server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnConfig {
    /// The `PANEL_SESSION_ID` of this session; also the correlation id for its telemetry.
    pub session_id: String,
    /// The worktree the agent runs in.
    pub cwd: PathBuf,
    /// The role the session is spawned for.
    pub profile: AgentSessionProfile,
    /// The Worker's loopback IPC base URL, e.g. `http://127.0.0.1:43117`.
    pub ipc_url: String,
    /// The `0600` token from `~/.panel/ipc.token`.
    pub ipc_token: String,
    /// The agent executable to spawn. A `PathBuf` rather than a name so a test can point at a
    /// deterministic stand-in and so production never depends on `PATH` lookups.
    pub pi_binary_path: PathBuf,
    /// The L1 extension manifests to load, emitted as `--extension <path>` per entry.
    ///
    /// A `pi` process only knows the tools its extensions register, so the Worker that spawns it
    /// decides which L1 surface exists inside the session: `pi-panel-bridge` (the `tool_call` guard
    /// and the `submit_stage2_*` seam) is loaded here, not by the operator's own `pi` config.
    pub extension_paths: Vec<PathBuf>,
    /// The requirement brief this session works for, when it is scoped to one.
    ///
    /// Injected as `PANEL_BRIEF_ID`; the L1 bridge stamps it on every ask and Tier 2 gate check, which
    /// is how `panel-hub` scopes a card, a one-shot approval, and a session to the brief that owns
    /// them (`docs/adr/0011-…`). A Stage 2 session is scoped to the brief it explores, so this is not
    /// the same thing as a ticket id.
    pub brief_id: Option<String>,
    /// Optional unified Linux Landlock sandbox specification (`ADR-0022`).
    pub sandbox: Option<crate::sandbox::ManagedSandboxSpec>,
}

/// A driver failure: the child could not be started or driven.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    /// The agent process could not be spawned, or its pipes failed.
    #[error("agent process I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// Managed sandbox setup failed (e.g. `SandboxMode::Required` on an unsupported host).
    #[error("managed sandbox error: {0}")]
    Sandbox(#[from] crate::sandbox::SandboxError),
    /// The child's `stdin` is closed, so no further command can be delivered.
    #[error("agent stdin is closed; the session can no longer accept commands")]
    StdinClosed,
    /// The spawned child did not expose the handle the driver needs.
    #[error("agent process did not expose its {0}")]
    MissingChildHandle(&'static str),
    /// A command could not be encoded as a JSONL record.
    #[error("failed to encode RPC command: {0}")]
    Encode(#[from] serde_json::Error),
}

/// The seam `panel-worker`'s scheduler compiles against: spawn a managed agent session.
///
/// Held behind `dyn` so a future driver (Claude Code, Codex) can be selected at runtime without
/// the scheduler knowing which agent it is driving.
#[async_trait]
pub trait AgentDriver: Send + Sync {
    /// Spawn a session for `cfg`, returning once the child process is running.
    async fn spawn(&self, cfg: SpawnConfig) -> Result<Box<dyn ManagedAgentSession>, DriverError>;
}

/// One live managed session.
///
/// All methods take `&mut self`: a session serializes its own writes, because two interleaved
/// JSONL records on one pipe would corrupt the stream.
#[async_trait]
pub trait ManagedAgentSession: Send + Sync {
    /// Send a prompt that starts (or continues) the agent's work.
    async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError>;

    /// Feed a verification failure back into the warm session, so a Phase A or Phase B retry
    /// repairs the same conversation instead of paying for a fresh one.
    async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError>;

    /// Ask the agent to stop, then guarantee the whole OS process group is gone.
    async fn abort(&mut self) -> Result<(), DriverError>;

    /// The OS process ID of the managed agent leader (also its process-group ID on Unix), if known.
    fn process_id(&self) -> Option<u32> {
        None
    }

    /// Subscribe to the session's typed telemetry. Each subscriber gets every event broadcast
    /// after the call, which is why callers subscribe before sending a prompt.
    fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent>;

    /// Subscribe to the child's `stderr` diagnostics.
    ///
    /// The seam a supervisor uses to attribute a diagnostic to a session; the `eprintln!` echo in
    /// [`pi`] is the reachable half when nobody subscribes. A driver with no `stderr` channel of its
    /// own returns a closed receiver, so a caller can subscribe unconditionally rather than
    /// downcasting to the concrete session type.
    fn subscribe_diagnostics(&self) -> broadcast::Receiver<AgentDiagnostic> {
        let (_sender, receiver) = broadcast::channel(1);
        receiver
    }

    /// Query the agent's session identity (`sessionFile` / `sessionId`) without starting a run.
    ///
    /// Returns `None` when the driver cannot answer — the agent does not support the query, the
    /// answer timed out, or the payload named neither identity form. A caller that gets `None` must
    /// not treat the session as dead: only [`AgentTelemetryEvent::ProcessExited`] says that. The
    /// default exists so a future driver without an RPC channel still compiles against the
    /// hosted-session supervisor.
    async fn session_identity(&mut self) -> Result<Option<PiSessionIdentity>, DriverError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn identity_candidates_cover_both_artifact_forms_without_duplicates() {
        let both = PiSessionIdentity {
            session_file: Some("/tmp/proj/.pi/sessions/abc.jsonl".to_owned()),
            session_id: Some("9f3a1c2b-7d4e-5f60".to_owned()),
        };
        assert_eq!(
            both.candidates(),
            vec![
                "/tmp/proj/.pi/sessions/abc.jsonl".to_owned(),
                "9f3a1c2b-7d4e-5f60".to_owned(),
            ]
        );

        // One form only: the other contributes nothing, and empties are dropped.
        let only_id = PiSessionIdentity {
            session_file: None,
            session_id: Some("9f3a1c2b-7d4e-5f60".to_owned()),
        };
        assert_eq!(only_id.candidates(), vec!["9f3a1c2b-7d4e-5f60".to_owned()]);

        // `pi` may report the same string for both fields; a duplicated candidate would make the
        // caller match one artifact twice.
        let same = PiSessionIdentity {
            session_file: Some("abc.jsonl".to_owned()),
            session_id: Some("abc.jsonl".to_owned()),
        };
        assert_eq!(same.candidates(), vec!["abc.jsonl".to_owned()]);

        assert!(PiSessionIdentity::default().candidates().is_empty());
    }

    #[test]
    fn get_state_payload_yields_an_identity_only_when_it_names_at_least_one_form() {
        let both = PiSessionIdentity::from_get_state_data(&json!({
            "sessionFile": "/tmp/proj/.pi/sessions/abc.jsonl",
            "sessionId": "9f3a1c2b-7d4e-5f60",
            "mode": "rpc"
        }))
        .expect("both forms present");
        assert_eq!(
            both,
            PiSessionIdentity {
                session_file: Some("/tmp/proj/.pi/sessions/abc.jsonl".to_owned()),
                session_id: Some("9f3a1c2b-7d4e-5f60".to_owned()),
            }
        );

        // Either form alone is enough; blank strings are not identity.
        assert_eq!(
            PiSessionIdentity::from_get_state_data(&json!({"sessionId": "uuid"})),
            Some(PiSessionIdentity {
                session_file: None,
                session_id: Some("uuid".to_owned()),
            })
        );
        assert_eq!(
            PiSessionIdentity::from_get_state_data(&json!({"sessionFile": "  "})),
            None
        );

        for data in [
            json!({}),
            json!({"sessionFile": "", "sessionId": null}),
            json!(null),
        ] {
            assert_eq!(
                PiSessionIdentity::from_get_state_data(&data),
                None,
                "data: {data}"
            );
        }
    }

    /// The trait default keeps a non-RPC driver compilable and answers "unknown" rather than
    /// pretending the session is dead.
    #[tokio::test]
    async fn the_default_session_identity_reports_unknown() {
        struct NoIdentityDriver;
        #[async_trait]
        impl ManagedAgentSession for NoIdentityDriver {
            async fn send_prompt(&mut self, _message: &str) -> Result<(), DriverError> {
                Ok(())
            }
            async fn inject_feedback(&mut self, _message: &str) -> Result<(), DriverError> {
                Ok(())
            }
            async fn abort(&mut self) -> Result<(), DriverError> {
                Ok(())
            }
            fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
                unimplemented!()
            }
        }

        let mut session = NoIdentityDriver;
        assert_eq!(
            session.session_identity().await.expect("no write error"),
            None
        );
    }
}
