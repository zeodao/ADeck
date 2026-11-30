# ADR 0012 — `solution-mcp` runs the Antigravity CLI (`agy`) directly from Rust and removes the Python runner

- Status: accepted
- Date: 2026-11-30
- Supersedes the Python SDK runner requirement in `docs/specs/m3-solution-mcp.md` (§Solution #3, §Implementation Decisions #1, #3) and `docs/architecture.md` §2–§3 (`Antigravity Python SDK Runner`)

The shipped `runners/agy_runner.py` attempted `from antigravity import Client` (which resolves to Python's stdlib XKCD easter-egg module) and added a redundant Python process layer solely to forward JSON to an external reasoning engine. We replace it with a pure Rust `AgyCliBackend` inside `solution-mcp` that spawns the host's Antigravity CLI (`agy`) directly, and remove `runners/agy_runner.py` and `AntigravitySdkBackend`.

## Context & Isolation Guarantees

- Each job spawns `agy --print --mode plan --disable-slash-commands --output-format text --json-schema <ProposalBody-schema>` (without `--continue` / `--conversation` / `--resume`), guaranteeing a **fresh single-turn session with zero accumulated chat history** so context never snowballs across rounds.
- Only an explicit `refine_solution` round includes the previous `ProposalBody`, Commander feedback, and `conflict_constraints` inside that single turn's prompt.
- Every invocation runs inside a fresh empty `tempfile::tempdir()` working directory and a dedicated process group (`process_group(0)`) with an RAII drop guard calling `panel_process::terminate_process_group`, preventing host file access and orphaned descendants.
- A dedicated `--project` (configurable via `SOLUTION_MCP_AGY_PROJECT`, default `panel-solution-mcp`) keeps automated blind proposals out of the operator's daily interactive `agy` conversation list without breaking `agy` authentication.
- Model and reasoning effort remain server-side operator config (`SOLUTION_MCP_AGY_MODEL`, `SOLUTION_MCP_AGY_EFFORT`), not per-brief protocol fields.

## Consequences

- `solution-mcp` ships as a pure Rust single binary with zero Python runtime dependency (in-process `MockSolutionBackend` remains for deterministic offline testing, and executable stub `agy` scripts exercise the real subprocess seam).
- Operators deploying `solution-mcp` only need an authenticated `agy` CLI on `PATH` (or `SOLUTION_MCP_AGY_BINARY`).
