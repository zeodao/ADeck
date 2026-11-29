# ADR 0004 — `solution-mcp` ships quota enforcement, not a per-invocation audit log

- Status: accepted
- Date: 2026-02-20
- Amends `docs/architecture.md` §3 (`token_auth`) and `docs/specs/m3-solution-mcp.md` US2, both of
  which promised "调用审计" / an invocation audit trail.
- Corrected 2026-02-21: the "Observable diagnostics" clause below was **not** implemented when this
  record was written (the crate had one `eprintln!`, the missing-tokens warning). It is implemented
  now, in `crates/solution-mcp/src/diagnostics.rs`, and the wording below matches the shipped lines.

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

Ship without a persistent audit log. Observable diagnostics are exactly two things:

1. **Process-level `stderr` diagnostics**, written by `crates/solution-mcp/src/diagnostics.rs` — one
   line each, all prefixed `solution-mcp:`, and the operator's log collector owns retention:
   - an **authentication failure**: `auth rejected: <reason>` (the reason names the failed check —
     missing header, non-Bearer scheme, unknown digest, revoked `token_id` — and never the secret);
   - a **quota rejection**: `quota rejected for token `<token_id>`: all <n> job slot(s) are in
     flight`;
   - every **job state transition**: `job <task_id> (token `<token_id>`) -> queued|running|
     succeeded|failed after <ms> ms`, with the backend diagnostic appended on `failed`.
   No logging dependency is added: each is one `eprintln!` of a line the module formats, and the
   formatting is unit-tested.
2. The **in-memory `JobManager` record** per task id: `queued` / `running` / `succeeded` / `failed`
   with the backend diagnostic when it failed, readable through `get_solution_status`.

`token_auth` therefore persists no `token_id`; the digest comparison is the whole check, and the
quota counter is the only per-token state. A `token_id` appears only in the `stderr` lines above and
in the in-memory `JobManager` record for the life of the process.

## Consequences

- The docs no longer claim a durable audit trail; anyone deploying `solution-mcp` for real knows to
  capture its `stderr` and to rely on `panel-hub`'s own record of the rounds it submitted.
- The compensating diagnostics are a contract, not a courtesy: a test asserts the shape of each of
  the three lines, so a refactor that drops them fails the suite.
- If an audit trail is required later, the decision to give this service durable state belongs in a
  new ADR that supersedes this one — it must say where the store lives and who rotates it.
