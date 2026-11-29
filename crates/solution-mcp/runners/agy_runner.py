#!/usr/bin/env python3
"""Stateless Antigravity Python SDK runner for the `solution-mcp` server.

The Rust side (`AntigravitySdkBackend`) spawns this script once per job, writes one UTF-8 JSON
document to `stdin`, closes `stdin`, and reads one JSON document from `stdout`:

* `stdin` — an `McpSolutionInput` (`brief`, `repo_facts`, `focus_hints`, `refinement_context`),
  plus the optional top-level key `schema_error_feedback` carrying the exact validation
  diagnostic when this is the single repair attempt after a refused response.
* `stdout` — exactly one JSON object: the `McpProposal`, i.e. `"source": "solution_mcp"` beside
  every `ProposalBody` field. Nothing else may be written to `stdout`, because the server parses
  the whole stream.
* `stderr` — every diagnostic, log line, and SDK traceback. Never data.

Exit codes: `0` the runner produced output (the server decides whether it is a valid proposal),
`2` the input was not a JSON document, `3` no reasoning client could be driven.

Blind-proposal invariants (enforced by `SYSTEM_PROMPT` and re-checked by the Rust wrapper):

1. design only against the module topology and public contract signatures in `SanitizedRepoFacts`;
2. every premise belongs in `assumptions`, tagged `verified_in_repo` only when its signature is
   literally present in `repo_facts.public_contracts`, and `inferred` otherwise;
3. `assumptions` is never empty — an empty list is a schema violation.

Local dry runs (deterministic, no network, no SDK):

    AGY_RUNNER_MODE=mock python3 agy_runner.py < input.json

`AGY_RUNNER_MOCK_FAIL` (`malformed`, `empty-assumptions`, `worker-source`) makes the first
response deliberately invalid, so the server's single-retry self-repair can be exercised end to
end; once `schema_error_feedback` arrives, the dry run repairs itself and answers validly.
"""

from __future__ import annotations

import json
import os
import sys

#: Environment variable selecting the reasoning client: `sdk` (default) or `mock`.
MODE_ENV = "AGY_RUNNER_MODE"
#: Environment variable making the mock mode emit a deliberately invalid first response.
MOCK_FAIL_ENV = "AGY_RUNNER_MOCK_FAIL"
#: The proposal source every document this runner emits must carry.
PROPOSAL_SOURCE = "solution_mcp"

SYSTEM_PROMPT = """\
You are the blind external solution architect of `solution-mcp`, a service that proposes an
architecture for a software requirement without ever seeing the repository's implementation code.

Anti-anchoring rules — these override every other consideration:

1. Design solely against the module topology and the public contract signatures given in
   `repo_facts` (a `SanitizedRepoFacts` document). You have no access to implementation bodies,
   private identifiers, git history, or the Worker's own proposal; do not speculate that you do.
2. Every architectural, dependency, library, or behavioural premise you rely on MUST appear in
   `assumptions`, and every entry MUST be classified by `provenance`:
   * `verified_in_repo` — ONLY when the exact signature is present in
     `repo_facts.public_contracts`. Quote it in the statement.
   * `inferred` — every other premise: extrapolated capability, unverified dependency, assumed
     behaviour, performance or data-shape guess.
   An assumption that misrepresents an inference as verified corrupts the downstream Stage 2.3
   reality check, which is worse than declaring the inference honestly.
3. `assumptions` MUST NOT be empty. An empty list is a schema violation: a proposal that claims
   it assumed nothing is hiding its assumptions.
4. If the input carries `schema_error_feedback`, this is the single repair attempt after your
   previous answer was refused. Fix exactly the violation it names while preserving the
   architectural content; do not redesign from scratch.

Output format — reply with exactly one JSON object and nothing else (no markdown fences, no
prose before or after):

{
  "source": "solution_mcp",
  "understanding": "one paragraph restating the requirement",
  "architecture_changes": ["..."],
  "interface_and_data_flow": "one paragraph",
  "ux_or_interaction_design": "one paragraph",
  "assumptions": [{"statement": "...", "provenance": "verified_in_repo" | "inferred"}],
  "risks_and_mitigations": [{"risk": "...", "mitigation": "..."}],
  "estimated_scope": {
    "complexity": "small" | "medium" | "large",
    "modules_touched": ["<REPO_ROOT>/..."],
    "estimated_ticket_count": 1
  }
}
"""


class RunnerError(RuntimeError):
    """The runner could not drive a reasoning client at all."""


def log(message: str) -> None:
    """Writes a diagnostic to `stderr`, which is never parsed as data."""
    print(f"agy_runner: {message}", file=sys.stderr, flush=True)


def read_payload() -> dict:
    """Reads the single JSON document the server writes to `stdin`."""
    raw = sys.stdin.read()
    if not raw.strip():
        raise RunnerError("no input document on stdin")
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        raise RunnerError("the input document must be a JSON object")
    return payload


def build_user_prompt(payload: dict, schema_error_feedback: "str | None") -> str:
    """Renders the blind inputs as the user turn handed to the reasoning client."""
    brief = payload.get("brief") or {}
    repo_facts = payload.get("repo_facts") or {}
    contracts = repo_facts.get("public_contracts") or []

    lines = [
        "Requirement brief",
        f"  title: {brief.get('title', '')}",
        f"  goal: {brief.get('goal', '')}",
        f"  target_modules: {json.dumps(brief.get('target_modules') or [])}",
        f"  constraints: {json.dumps(brief.get('constraints') or [])}",
        "",
        "Sanitized repository facts (type and trait signatures only)",
        f"  head_commit_sha: {repo_facts.get('head_commit_sha', '')}",
    ]
    for contract in contracts:
        lines.append(
            "  - {kind} {signature} at {path}".format(
                kind=contract.get("item_kind", "item"),
                signature=contract.get("signature", ""),
                path=contract.get("path", ""),
            )
        )
    for debt in repo_facts.get("constraints_and_debt") or []:
        lines.append(f"  - constraint: {debt}")

    focus_hints = payload.get("focus_hints") or []
    if focus_hints:
        lines.extend(["", "Focus hints"] + [f"  - {hint}" for hint in focus_hints])

    refinement = payload.get("refinement_context")
    if refinement:
        previous = refinement.get("previous_proposal") or {}
        lines.extend(
            [
                "",
                "This is a refinement round. Revise the previous proposal.",
                f"  previous understanding: {previous.get('understanding', '')}",
                f"  commander feedback: {refinement.get('human_feedback', '')}",
                "  conflict constraints: "
                + json.dumps(refinement.get("conflict_constraints") or []),
            ]
        )

    if schema_error_feedback:
        lines.extend(
            [
                "",
                "Your previous answer was refused by the schema validator:",
                f"  {schema_error_feedback}",
                "Answer again with a valid document, preserving the architecture.",
            ]
        )

    return "\n".join(lines)


def _mock_assumptions(payload: dict) -> list:
    """Deterministic assumptions: facts for what `public_contracts` proves, inferences otherwise."""
    repo_facts = payload.get("repo_facts") or {}
    assumptions = [
        {
            "statement": '{signature} is declared at {path}'.format(
                signature=contract.get("signature", ""),
                path=contract.get("path", ""),
            ),
            "provenance": "verified_in_repo",
        }
        for contract in repo_facts.get("public_contracts") or []
    ]
    assumptions.append(
        {
            "statement": (
                "the external host can reach the Antigravity model endpoint when this runner "
                "runs in sdk mode"
            ),
            "provenance": "inferred",
        }
    )
    assumptions.append(
        {
            "statement": (
                "the calling service tolerates a proposal that touches only the modules named "
                "in the brief"
            ),
            "provenance": "inferred",
        }
    )
    return assumptions


def _mock_document(payload: dict, schema_error_feedback: "str | None") -> dict:
    """A deterministic, schema-valid `McpProposal` for a brief, for local dry runs and CI."""
    brief = payload.get("brief") or {}
    repo_facts = payload.get("repo_facts") or {}
    contracts = repo_facts.get("public_contracts") or []
    modules = brief.get("target_modules") or ["<REPO_ROOT>/crates/solution-mcp"]
    refinement = payload.get("refinement_context")
    title = brief.get("title") or "the requirement"

    understanding = (
        f"{title}: {brief.get('goal', 'generate a blind proposal')} "
        "The design below is anchored only on the sanitized public contracts."
    )
    if refinement:
        understanding += f" Refinement request: {refinement.get('human_feedback', '')}."
    if schema_error_feedback:
        understanding += f" Repaired after: {schema_error_feedback}"

    document = {
        "source": PROPOSAL_SOURCE,
        "understanding": understanding,
        "architecture_changes": [
            "keep {} as the only module surface the change needs".format(modules[0]),
            "introduce the smallest seam that satisfies {}".format(
                brief.get("goal") or "the stated goal"
            ),
        ],
        "interface_and_data_flow": (
            "The caller submits the brief and sanitized facts, receives a task handle, and reads "
            "the proposal once the backend has answered; no implementation bodies cross the seam."
        ),
        "ux_or_interaction_design": (
            "No new end-user surface: the Commander reviews the proposal beside the Worker's own "
            "and resolves the inferred premises it raises."
        ),
        "assumptions": _mock_assumptions(payload),
        "risks_and_mitigations": [
            {
                "risk": "an inferred premise turns out to be impossible in the real repository",
                "mitigation": "tag it inferred so Stage 2.3 reality-checks it against source code",
            },
            {
                "risk": "the reasoning backend hangs and burns a quota slot",
                "mitigation": "supervise the runner under a hard job timeout and kill its group",
            },
        ],
        "estimated_scope": {
            "complexity": "small" if len(contracts) <= 1 else "medium",
            "modules_touched": list(modules),
            "estimated_ticket_count": max(1, len(modules)),
        },
    }
    return document


def mock_output(payload: dict, schema_error_feedback: "str | None") -> str:
    """The `AGY_RUNNER_MODE=mock` dry run: deterministic, offline, optionally invalid once."""
    document = _mock_document(payload, schema_error_feedback)
    fail_mode = os.environ.get(MOCK_FAIL_ENV, "").strip().lower()

    # The deliberate failure only happens before the repair attempt; once the server feeds the
    # diagnostic back, the dry run repairs itself exactly like a real model would.
    if fail_mode and not schema_error_feedback:
        log(f"mock mode: emitting a deliberately invalid first response ({fail_mode})")
        if fail_mode == "malformed":
            return json.dumps(document)[:-40]
        if fail_mode == "empty-assumptions":
            document["assumptions"] = []
        elif fail_mode == "worker-source":
            document["source"] = "worker"
        else:
            log(f"ignoring unknown {MOCK_FAIL_ENV}={fail_mode!r}")

    return json.dumps(document, ensure_ascii=False)


def run_antigravity_sdk(payload: dict, schema_error_feedback: "str | None") -> str:
    """Drives the Antigravity Python SDK and returns the model's raw text.

    The text is returned unparsed on purpose: judging schema conformance is the Rust validating
    wrapper's job, and it needs the raw text to tell the model exactly what was wrong on the
    single repair attempt.
    """
    try:
        from antigravity import Client  # type: ignore[import-not-found]
    except ImportError as error:  # pragma: no cover - depends on the operator's host
        raise RunnerError(
            "the Antigravity Python SDK is not installed on this host; install it, configure a "
            f"different runner, or set {MODE_ENV}=mock for a dry run"
        ) from error

    prompt = build_user_prompt(payload, schema_error_feedback)
    try:  # pragma: no cover - requires the external SDK and network access
        response = Client().generate(system_prompt=SYSTEM_PROMPT, prompt=prompt)
    except Exception as error:  # noqa: BLE001 - any SDK failure is a runner failure
        raise RunnerError(f"the Antigravity SDK call failed: {error}") from error

    text = getattr(response, "text", None)
    if text is None:
        text = str(response)
    log(f"sdk mode: received {len(text)} characters from the model")
    return text


def main() -> int:
    """Reads the job input, runs one generation, writes one JSON document."""
    try:
        payload = read_payload()
    except (json.JSONDecodeError, RunnerError) as error:
        log(f"invalid input: {error}")
        return 2

    schema_error_feedback = payload.get("schema_error_feedback")
    mode = os.environ.get(MODE_ENV, "sdk").strip().lower()

    try:
        if mode == "mock":
            output = mock_output(payload, schema_error_feedback)
        elif mode == "sdk":
            output = run_antigravity_sdk(payload, schema_error_feedback)
        else:
            log(f"unknown {MODE_ENV}={mode!r}; expected 'sdk' or 'mock'")
            return 2
    except RunnerError as error:
        log(str(error))
        return 3

    sys.stdout.write(output.strip())
    sys.stdout.write("\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
