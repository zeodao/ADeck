// `submit_stage2_explore` / `submit_stage2_compare`: the in-turn self-repair loop end to end.
//
// This is the highest seam the ticket has for Stage 2 (`docs/specs/m6-agent-plugins.md` §Testing):
// the tool's real `execute()` against a real loopback IPC server that rejects the first submission
// with `422` and accepts the second. Nothing here mocks the client, the transport, or the envelope.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Check, Errors } from "typebox/schema";

import { PanelIpcClient } from "../src/ipc-client.ts";
import type { ToolExecutionResult } from "../src/pi-api.ts";
import {
  STAGE2_SUBMIT_COMPARE_ENDPOINT,
  STAGE2_SUBMIT_EXPLORE_ENDPOINT,
  createSubmitCompareTool,
  createSubmitExploreTool,
} from "../src/tools/stage2-submit.ts";
import { FakeIpcServer, unusedLoopbackUrl } from "./support/ipc-server.ts";

const SESSION_ID = "sess-stage2-1";

const REPO_FACTS = {
  brief_id: "brief-1",
  head_commit_sha: "958c7b4",
  public_contracts: [],
  constraints_and_debt: [],
};

const PROPOSAL = {
  understanding: "Stage 2 must submit a validated ticket DAG.",
  architecture_changes: [],
  interface_and_data_flow: "",
  ux_or_interaction_design: "",
  assumptions: [],
  risks_and_mitigations: [],
  estimated_scope: { complexity: "medium" as const, modules_touched: [], estimated_ticket_count: 2 },
};

const COMPARISON_REPORT = {
  schema_version: "1.0.0",
  project_id: "proj-1",
  brief_id: "brief-1",
  proposal_round: 2,
  parent_round: null,
  head_commit_sha: "958c7b4",
  fast_track: false,
  degraded_single_proposal: false,
  worker_proposal: PROPOSAL,
  mcp_proposal: PROPOSAL,
  reality_checks: [],
  mcp_steelman_strengths: [],
  adopted_from_mcp: [],
  rejected_from_mcp: [],
  synthesized_proposal: PROPOSAL,
  execution_plan: { brief_id: "brief-1", tickets: [] },
  open_questions: [],
};

const VIOLATIONS = [
  {
    source: "sanitizer",
    field_path: "repo_facts.constraints_and_debt[0]",
    code: "sanitizer.secret_detected",
    message: "the artifact contains a credential",
    remediation_hint: "describe the credential by name instead of pasting it",
  },
  {
    source: "sanitizer",
    field_path: "worker_proposal.understanding",
    code: "sanitizer.private_ip",
    message: "the artifact contains a private network address",
    remediation_hint: "say 'the staging host' instead of pasting the address",
  },
];

function text(result: ToolExecutionResult): string {
  return result.content.map((part) => (part.type === "text" ? part.text : "")).join("\n");
}

test("a 422 is repaired in the same turn: violations come back as an error, the retry succeeds", async () => {
  let call = 0;
  const server = await FakeIpcServer.start(() => {
    call += 1;
    if (call === 1) {
      return { status: 422, body: { type: "violations", data: { status: 422, session_id: SESSION_ID, violations: VIOLATIONS } } };
    }
    return {
      status: 200,
      body: {
        type: "stage2_explore_accepted",
        data: { session_id: SESSION_ID, scrubbed_repo_facts: REPO_FACTS, scrubbed_worker_proposal: PROPOSAL },
      },
    };
  });
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createSubmitExploreTool({ client, sessionId: SESSION_ID });
    const params = {
      brief_id: "brief-1",
      proposal_round: 1,
      head_commit_sha: "958c7b4",
      repo_facts: REPO_FACTS,
      worker_proposal: PROPOSAL,
    };

    const first = await tool.execute("call-1", params, undefined, undefined, undefined as never);
    assert.equal(first.isError, true, "a 422 must surface as a failed tool call");
    const firstText = text(first);
    for (const violation of VIOLATIONS) {
      assert.ok(firstText.includes(violation.field_path), `missing field path ${violation.field_path}`);
      assert.ok(firstText.includes(violation.message), `missing message ${violation.message}`);
      assert.ok(
        firstText.includes(violation.remediation_hint),
        `missing remediation hint ${violation.remediation_hint}`,
      );
    }
    assert.match(firstText, /\[sanitizer\] repo_facts\.constraints_and_debt\[0\]/);
    assert.match(firstText, /same turn/);

    const second = await tool.execute("call-2", params, undefined, undefined, undefined as never);
    assert.notEqual(second.isError, true, `the retry must succeed: ${text(second)}`);

    const recorded = server.requestsTo(STAGE2_SUBMIT_EXPLORE_ENDPOINT);
    assert.equal(recorded.length, 2, "both attempts hit the real endpoint");
    assert.equal(recorded[0]?.token, "tok-abc", "the IPC token travels on every attempt");
    assert.deepEqual(recorded[0]?.body, {
      type: "stage2_submit_explore",
      data: { session_id: SESSION_ID, ...params },
    });
  } finally {
    await server.stop();
  }
});

test("an accepted exploration submission tells the agent to conclude Stage 2.1, not to keep exploring", async () => {
  // The old success text said "Continue the Stage 2.1 work.", which reads as *keep going* to a model
  // that has just finished: it kept exploring, spent the turn budget, and re-submitted. The accepted
  // submission is terminal for the round, so the text has to say so.
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "stage2_explore_accepted", data: { session_id: SESSION_ID, scrubbed_repo_facts: REPO_FACTS } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createSubmitExploreTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute(
      "call-1",
      {
        brief_id: "brief-1",
        proposal_round: 1,
        head_commit_sha: "958c7b4",
        repo_facts: REPO_FACTS,
        worker_proposal: PROPOSAL,
      },
      undefined,
      undefined,
      undefined as never,
    );

    assert.notEqual(result.isError, true, text(result));
    const accepted = text(result);
    assert.match(accepted, /accepted/i);
    assert.match(accepted, /Stage 2\.1/);
    assert.match(accepted, /conclud/i, `the agent must be told the round is over: ${accepted}`);
    assert.doesNotMatch(accepted, /Continue the Stage 2\.1 work/);
  } finally {
    await server.stop();
  }
});

test("submit_stage2_compare posts the report to its own endpoint", async () => {
  const report = COMPARISON_REPORT;
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "stage2_compare_accepted",
      data: { session_id: SESSION_ID, scrubbed_report: report },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createSubmitCompareTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute(
      "call-1",
      { brief_id: "brief-1", proposal_round: 2, head_commit_sha: "958c7b4", report },
      undefined,
      undefined,
      undefined as never,
    );

    assert.notEqual(result.isError, true, text(result));
    const recorded = server.requestsTo(STAGE2_SUBMIT_COMPARE_ENDPOINT);
    assert.equal(recorded.length, 1);
    assert.deepEqual(recorded[0]?.body, {
      type: "stage2_submit_compare",
      data: {
        session_id: SESSION_ID,
        brief_id: "brief-1",
        proposal_round: 2,
        head_commit_sha: "958c7b4",
        report,
      },
    });
  } finally {
    await server.stop();
  }
});

test("a compare 422 names the DAG cycle field so the agent can repair it", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 422,
    body: {
      type: "violations",
      data: {
        status: 422,
        session_id: SESSION_ID,
        violations: [
          {
            source: "dag",
            field_path: "report.execution_plan.tickets[1].depends_on",
            code: "dag.cycle_detected",
            message: "ticket b waits on ticket a, which waits on ticket b",
            remediation_hint: "break the cycle by removing one of the two dependency edges",
          },
        ],
      },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createSubmitCompareTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute(
      "call-1",
      { brief_id: "brief-1", proposal_round: 1, head_commit_sha: "958c7b4", report: COMPARISON_REPORT },
      undefined,
      undefined,
      undefined as never,
    );

    assert.equal(result.isError, true);
    assert.match(text(result), /report\.execution_plan\.tickets\[1\]\.depends_on/);
    assert.match(text(result), /break the cycle/);
  } finally {
    await server.stop();
  }
});

test("a stale token is reported as an error the agent can act on, not as a success", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 401,
    body: { status: 401, code: "invalid_ipc_token", message: "the token does not match ~/.panel/ipc.token" },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "stale" });
    const tool = createSubmitExploreTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute(
      "call-1",
      { brief_id: "b", proposal_round: 1, head_commit_sha: "958c7b4", repo_facts: REPO_FACTS, worker_proposal: PROPOSAL },
      undefined,
      undefined,
      undefined as never,
    );

    assert.equal(result.isError, true);
    assert.match(text(result), /PANEL_IPC_TOKEN|ipc\.token/);
  } finally {
    await server.stop();
  }
});

test("a Worker that is not running is a reported IPC failure", async () => {
  const client = new PanelIpcClient({ baseUrl: await unusedLoopbackUrl(), token: "tok-abc" });
  const tool = createSubmitExploreTool({ client, sessionId: SESSION_ID });
  const result = await tool.execute(
    "call-1",
    { brief_id: "b", proposal_round: 1, head_commit_sha: "958c7b4", repo_facts: REPO_FACTS, worker_proposal: PROPOSAL },
    undefined,
    undefined,
    undefined as never,
  );

  assert.equal(result.isError, true);
  assert.match(text(result), /did not answer|did not answer:/);
});

interface JsonSchemaNode {
  properties?: Record<string, JsonSchemaNode>;
  required?: string[];
  items?: JsonSchemaNode;
  oneOf?: JsonSchemaNode[];
  anyOf?: JsonSchemaNode[];
  const?: string;
  $ref?: string;
  $defs?: Record<string, JsonSchemaNode>;
}

function derefSchema(node: JsonSchemaNode, defs: Record<string, JsonSchemaNode>): JsonSchemaNode {
  if (node.$ref) {
    const name = node.$ref.replace(/^#\/\$defs\//, "");
    return derefSchema(defs[name] ?? {}, defs);
  }
  return node;
}

function assertObjectSchemaParity(
  actual: JsonSchemaNode,
  expected: JsonSchemaNode,
  defs: Record<string, JsonSchemaNode>,
  label: string,
): void {
  const exp = derefSchema(expected, defs);
  if (exp.oneOf) {
    const expectedLiterals = exp.oneOf.map((v) => v.const).filter(Boolean).sort();
    const actualLiterals = (actual.anyOf ?? actual.oneOf ?? []).map((v) => v.const).filter(Boolean).sort();
    assert.deepEqual(actualLiterals, expectedLiterals, `${label} enum variants mismatch`);
    return;
  }
  if (exp.anyOf) {
    const nonNullExp = exp.anyOf.find((v) => v.$ref || v.properties);
    const nonNullAct = (actual.anyOf ?? []).find((v) => v.properties);
    if (nonNullExp && nonNullAct) {
      assertObjectSchemaParity(nonNullAct, nonNullExp, defs, label);
    }
    return;
  }
  if (exp.items && actual.items) {
    assertObjectSchemaParity(actual.items, exp.items, defs, `${label}[]`);
    return;
  }
  if (!exp.properties) {
    return;
  }
  const actualProps = actual.properties ?? {};
  assert.deepEqual(
    Object.keys(actualProps).sort(),
    Object.keys(exp.properties).sort(),
    `${label} properties mismatch`,
  );
  assert.deepEqual(
    [...(actual.required ?? [])].sort(),
    [...(exp.required ?? [])].sort(),
    `${label} required fields mismatch`,
  );
  for (const [key, expChild] of Object.entries(exp.properties)) {
    assertObjectSchemaParity(actualProps[key]!, expChild, defs, `${label}.${key}`);
  }
}

test("TypeBox schemas for submit_stage2_explore and submit_stage2_compare match committed JSON Schemas", () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../..");
  const loadSchema = (name: string): JsonSchemaNode =>
    JSON.parse(readFileSync(path.join(repoRoot, "schemas/json", `${name}.schema.json`), "utf8"));

  const client = new PanelIpcClient({ baseUrl: "http://127.0.0.1:1", token: "tok" });
  const exploreTool = createSubmitExploreTool({ client, sessionId: SESSION_ID });
  const compareTool = createSubmitCompareTool({ client, sessionId: SESSION_ID });

  const repoFactsSchema = loadSchema("SanitizedRepoFacts");
  assertObjectSchemaParity(
    (exploreTool.parameters as unknown as JsonSchemaNode).properties!.repo_facts!,
    repoFactsSchema,
    repoFactsSchema.$defs ?? {},
    "SanitizedRepoFacts",
  );

  const proposalSchema = loadSchema("ProposalBody");
  assertObjectSchemaParity(
    (exploreTool.parameters as unknown as JsonSchemaNode).properties!.worker_proposal!,
    proposalSchema,
    proposalSchema.$defs ?? {},
    "ProposalBody",
  );

  const comparisonSchema = loadSchema("ComparisonReport");
  assertObjectSchemaParity(
    (compareTool.parameters as unknown as JsonSchemaNode).properties!.report!,
    comparisonSchema,
    comparisonSchema.$defs ?? {},
    "ComparisonReport",
  );

  const localIpcSchema = loadSchema("LocalIpcRequest");
  const localIpcDefs = localIpcSchema.$defs ?? {};
  const exploreRequestSchema = localIpcDefs["Stage2ExploreSubmitRequest"]!;
  const exploreParamsNode = exploreTool.parameters as unknown as JsonSchemaNode;
  // `session_id` is injected from `PANEL_SESSION_ID` by `createSubmitExploreTool.execute`, not passed by the LLM.
  assertObjectSchemaParity(
    {
      ...exploreParamsNode,
      properties: { session_id: { type: "string" } as JsonSchemaNode, ...exploreParamsNode.properties },
      required: ["session_id", ...(exploreParamsNode.required ?? [])],
    },
    exploreRequestSchema,
    localIpcDefs,
    "Stage2ExploreSubmitRequest",
  );

  const compareRequestSchema = localIpcDefs["Stage2CompareSubmitRequest"]!;
  const compareParamsNode = compareTool.parameters as unknown as JsonSchemaNode;
  assertObjectSchemaParity(
    {
      ...compareParamsNode,
      properties: { session_id: { type: "string" } as JsonSchemaNode, ...compareParamsNode.properties },
      required: ["session_id", ...(compareParamsNode.required ?? [])],
    },
    compareRequestSchema,
    localIpcDefs,
    "Stage2CompareSubmitRequest",
  );
});

test("Stage 2 explore and compare payloads with OpenQuestion extras and DomainDocDraft validate against JSON Schemas", async () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../..");
  const loadSchema = (name: string): Record<string, unknown> =>
    JSON.parse(readFileSync(path.join(repoRoot, "schemas/json", `${name}.schema.json`), "utf8")) as Record<
      string,
      unknown
    >;

  const localIpcSchema = loadSchema("LocalIpcRequest");
  const comparisonReportSchema = loadSchema("ComparisonReport");

  const posted: unknown[] = [];
  const server = await FakeIpcServer.start((request) => {
    posted.push(request.body);
    return { status: 200, body: { type: "stage2_accepted", data: {} } };
  });

  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok" });
    const exploreTool = createSubmitExploreTool({ client, sessionId: SESSION_ID });
    const compareTool = createSubmitCompareTool({ client, sessionId: SESSION_ID });

    const sampleQuestion = {
      question_id: "q-1",
      question: "Which isolation mode should Stage 3 use?",
      options: ["session_implement_flow", "native_dag"],
      mandatory: true,
      recommended: "session_implement_flow",
      allow_custom_answer: true,
      answer: null,
    };

    const sampleDomainDocDraft = {
      glossary_updates: [
        {
          term: "ImplementFlow",
          definition: "Session-mode Stage 3 execution delegated to /pi-matt-implement-flow.",
          section: "Stage 3",
        },
      ],
      adr_drafts: [
        {
          filename: "0014-stage3-delegates-to-implement-flow-session.md",
          title: "Stage 3 delegates to implement-flow",
          status: "accepted",
          context: "Duplicating review loops in Rust adds divergence.",
          decision: "Delegate Stage 3 to session-mode /pi-matt-implement-flow.",
          consequences: ["Single orchestrator session"],
        },
      ],
    };

    const exploreResult = await exploreTool.execute(
      "call-explore",
      {
        brief_id: "brief-1",
        proposal_round: 1,
        head_commit_sha: "958c7b4",
        repo_facts: REPO_FACTS,
        worker_proposal: PROPOSAL,
        grill_questions: [sampleQuestion],
        exposed_files: ["crates/panel-protocol/src/lib.rs"],
        domain_doc_draft: sampleDomainDocDraft,
      },
      undefined,
      undefined,
      undefined as never,
    );
    assert.equal(exploreResult.isError, undefined);

    const report = {
      ...COMPARISON_REPORT,
      open_questions: [sampleQuestion],
      domain_doc_draft: sampleDomainDocDraft,
    };

    const compareResult = await compareTool.execute(
      "call-compare",
      {
        brief_id: "brief-1",
        proposal_round: 2,
        head_commit_sha: "958c7b4",
        report,
      },
      undefined,
      undefined,
      undefined as never,
    );
    assert.equal(compareResult.isError, undefined);

    assert.equal(posted.length, 2);
    for (const envelope of posted) {
      const valid = Check(localIpcSchema, envelope);
      assert.equal(
        valid,
        true,
        `LocalIpcRequest schema validation failed: ${JSON.stringify([...Errors(localIpcSchema, envelope)])}`,
      );
    }

    const reportValid = Check(comparisonReportSchema, report);
    assert.equal(
      reportValid,
      true,
      `ComparisonReport schema validation failed: ${JSON.stringify([...Errors(comparisonReportSchema, report)])}`,
    );
  } finally {
    await server.stop();
  }
});
