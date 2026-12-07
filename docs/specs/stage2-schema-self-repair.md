# Stage 2 Submission Schema & Multi-Violation Self-Repair (`stage2-schema-self-repair`)

> **Incident / Evidence**: Remote `pi` Stage 2.3 (`stage2_compare`) session log `/tmp/2026-12-07T07-27-36-607Z_01a24f66-a49f-719e-95de-05835ddc8172.jsonl` timed out at `1800s` (`DEFAULT_STAGE2_TIMEOUT` in `crates/panel-worker/src/explore_compare_runner.rs`). After finishing codebase exploration in ~3.5 minutes, the agent spent ~23 minutes making 12 consecutive `submit_stage2_compare` calls, failing one field at a time (`assumption` → `ticket_id` → `shared_readonly_paths` → `verify_cmds` → `mcp_steelman_strengths` → `OpenQuestion` → `question_id` → `mandatory` → `verdict` → `confirmed` → `note`).
> **Local Tracker**: `.scratch/stage2-schema-self-repair/{spec.md,issues/*.md}`
> **Related Specs**: [m6-agent-plugins.md](file:///home/zd/panel/docs/specs/m6-agent-plugins.md) · [m4-panel-worker.md](file:///home/zd/panel/docs/specs/m4-panel-worker.md) · [stage2-dual-proposal.md](file:///home/zd/panel/docs/specs/stage2-dual-proposal.md)

---

## Problem Statement

1. **Opaque Tool Schemas in `pi-panel-bridge`**: `packages/pi-panel-bridge/src/tools/stage2-submit.ts` defines `report` (`ComparisonReport`), `repo_facts` (`SanitizedRepoFacts`), and `worker_proposal` (`ProposalBody`) as `Type.Record(Type.String(), Type.Unknown())`. Because the LLM receives `{ type: "object", additionalProperties: true }` with no nested property definitions or enum variants, it has to guess every nested struct field name, type, and enum value.
2. **Fail-Fast `serde_json` Parsing in `panel-worker`**: `crates/panel-worker/src/local_ipc.rs` (`parse_request`) calls `serde_json::from_slice::<LocalIpcRequest>(body)`, which aborts on the **first** deserialization error with path `$` and a byte offset. When multiple fields are wrong, the agent must regenerate the entire ~27 KB payload once per field, exhausting the 30-minute Stage 2 budget.

---

## Design Decisions

1. **Exact Nested TypeBox Schemas (`pi-panel-bridge`)**:
   - Replace `Type.Record(Type.String(), Type.Unknown())` in `stage2-submit.ts` for `ComparisonReport`, `ProposalBody`, and `SanitizedRepoFacts` with full nested TypeBox schemas matching `schemas/json/{ComparisonReport,ProposalBody,SanitizedRepoFacts}.schema.json` (derived from `crates/panel-protocol/src/domain.rs`).
   - Add automated tests in `packages/pi-panel-bridge/test/` that load the committed `schemas/json/*.schema.json` files and verify structural parity (required fields, property names, enum variants, nullable fields) so Rust and TypeScript contracts cannot drift silently.
2. **Multi-Violation JSON Schema Pre-Validation (`panel-worker`)**:
   - Add `jsonschema = { version = "0.63.2", default-features = false }` (already in `Cargo.lock`) to `crates/panel-worker/Cargo.toml`.
   - In `local_ipc.rs` (`parse_request`), when `serde_json::from_slice::<LocalIpcRequest>(body)` fails on valid JSON, validate the parsed `serde_json::Value` against the committed `schemas/json/LocalIpcRequest.schema.json` (`include_str!`) and return **all** schema violations with their real JSON paths (e.g. `$.data.report.reality_checks[0].verdict`) in a single `422 IpcValidationErrorResponse`.
   - Keep `crates/panel-protocol` zero-I/O (do not add runtime `jsonschema` dependency to `panel-protocol`).
3. **Scope**: Cover both `submit_stage2_compare` (Stage 2.3) and `submit_stage2_explore` (Stage 2.1).

---

## Verification Gate

- `pnpm --filter pi-panel-bridge typecheck`
- `pnpm --filter pi-panel-bridge test`
- `cargo test -p panel-worker local_ipc::`
- `cargo clippy -p panel-worker --all-targets -- -D warnings`
