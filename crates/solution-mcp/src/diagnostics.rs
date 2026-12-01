//! The process-level `stderr` diagnostics that stand in for an invocation audit log.
//!
//! `docs/adr/0004-mcp-invocation-audit-is-not-shipped.md` decided this service owns no durable
//! store, so its observability contract is exactly three classes of line on `stderr` — the
//! operator's log collector owns retention:
//!
//! * an **authentication failure** ([`auth_rejection`]),
//! * a **quota rejection** ([`quota_rejection`]), and
//! * every **job state transition** ([`job_transition`]).
//!
//! No logging dependency is involved: each caller writes one [`eprintln!`] of a line this module
//! formats. The formatting lives here, rather than inline at the call sites, for two reasons: the
//! shape is assertable without capturing a process's standard error, and every line stays greppable
//! under one prefix ([`PREFIX`]) so a collector can select them with a single rule.
//!
//! Nothing here ever prints a credential: a rejected request contributes its [`TokenAuthError`]
//! (which describes the *shape* of the failure, and only names a `token_id` in the revoked-token
//! case), and a job line carries `token_id`, `task_id`, state, and timing — never the bearer secret
//! or the proposal body.

use crate::token_auth::{QuotaExceeded, TokenAuthError};

/// The prefix every diagnostic line starts with.
pub const PREFIX: &str = "solution-mcp:";

/// One authentication failure: which request shape was refused and why.
///
/// `peer` is the transport peer when the caller knows it (the HTTP surface does not), so an
/// operator can tell a misconfigured client from a probe.
pub fn auth_rejection(error: &TokenAuthError, peer: Option<&str>) -> String {
    match peer {
        Some(peer) => format!("{PREFIX} auth rejected from {peer}: {error}"),
        None => format!("{PREFIX} auth rejected: {error}"),
    }
}

/// One quota rejection: which token is saturated and why the job was refused.
pub fn quota_rejection(exceeded: &QuotaExceeded) -> String {
    format!(
        "{PREFIX} quota rejected for token `{}`: all {} job slot(s) are in flight",
        exceeded.token_id, exceeded.max_concurrent_jobs
    )
}

/// One job state transition, with the elapsed milliseconds since the job was accepted.
///
/// `detail` carries the backend diagnostic on `failed` and is absent otherwise, so a healthy job's
/// line stays one short, parseable record.
pub fn job_transition(
    task_id: &str,
    token_id: &str,
    state: &str,
    elapsed_ms: u128,
    detail: Option<&str>,
) -> String {
    let line =
        format!("{PREFIX} job {task_id} (token `{token_id}`) -> {state} after {elapsed_ms} ms");
    match detail {
        Some(detail) => format!("{line}: {detail}"),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_auth_failure_names_the_reason_and_never_the_credential() {
        let line = auth_rejection(&TokenAuthError::UnknownToken, None);
        assert_eq!(
            line,
            "solution-mcp: auth rejected: bearer token is not a configured solution-mcp \
             (Domain C) credential"
        );
        let with_peer = auth_rejection(&TokenAuthError::NotBearerScheme, Some("10.0.0.4:51234"));
        assert!(with_peer.starts_with(PREFIX), "{with_peer}");
        assert!(with_peer.contains("10.0.0.4:51234"), "{with_peer}");
        assert!(
            !with_peer.contains("mcp_live_"),
            "the line never echoes a credential: {with_peer}"
        );
    }

    #[test]
    fn a_revoked_token_is_named_by_id() {
        let line = auth_rejection(
            &TokenAuthError::RevokedToken("hub-client-a".to_string()),
            None,
        );
        assert!(line.contains("hub-client-a"), "{line}");
        assert!(line.contains("revoked"), "{line}");
    }

    #[test]
    fn a_quota_rejection_names_the_token_and_its_limit() {
        let line = quota_rejection(&QuotaExceeded {
            token_id: "hub-client-a".to_string(),
            max_concurrent_jobs: 2,
        });
        assert!(line.starts_with(PREFIX), "{line}");
        assert!(line.contains("quota rejected"), "{line}");
        assert!(line.contains("hub-client-a"), "{line}");
        assert!(line.contains('2'), "{line}");
    }

    #[test]
    fn a_job_transition_names_the_task_the_token_the_state_and_the_duration() {
        let line = job_transition("task-000001", "hub-client-a", "running", 12, None);
        assert_eq!(
            line,
            "solution-mcp: job task-000001 (token `hub-client-a`) -> running after 12 ms"
        );

        let failed = job_transition(
            "task-000002",
            "hub-client-a",
            "failed",
            7_000,
            Some("job timed out after 7s"),
        );
        assert!(failed.contains("-> failed"), "{failed}");
        assert!(failed.ends_with(": job timed out after 7s"), "{failed}");
    }
}
