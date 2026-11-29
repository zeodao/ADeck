# ADR 0004 — `solution-mcp` ships quota enforcement, not a per-invocation audit log

- Status: accepted
- Date: 2026-02-20
- Amends `docs/architecture.md` §3 (`token_auth`) and `docs/specs/m3-solution-mcp.md` US2, both of
  which promised "调用审计" / an invocation audit trail.

## Context

The M3 spec asks `token_auth` for independent Bearer authentication, a per-token concurrency quota,
and an invocation audit log. The first two are shipped and tested: tokens are registered by SHA-256
digest (`McpTokenConfig::from_plaintext` / `new`), a rejected credential answers `401`, and an
exhausted quota answers `429` with an explicit `JobPermit` release on completion.

An audit log would need a durability target the service does not have. `solution-mcp` owns no
database, deliberately: it is stateless per job, so a crashing job cannot poison the next one. Adding
a writable audit store would give the external service state to lose, rotate and protect — a much
larger decision than "log a line".

## Decision

Ship without a persistent audit log. Observable diagnostics today are:

- process-level `stderr` diagnostics on authentication failure, quota rejection, and job state
  transitions (the operator's log collector owns retention), and
- the in-memory `JobManager` record per task id: `queued` / `running` / `succeeded` / `failed` with
  the backend diagnostic when it failed.

`token_auth` therefore does not persist or return `token_id`; the digest comparison is the whole
check, and the quota counter is the only per-token state.

## Consequences

- The docs no longer claim an audit trail; anyone deploying `solution-mcp` for real knows to capture
  its `stderr` and to rely on `panel-hub`'s own record of the rounds it submitted.
- If an audit trail is required later, the decision to give this service durable state belongs in a
  new ADR that supersedes this one — it must say where the store lives and who rotates it.
