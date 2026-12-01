/**
 * The L1 leg: `packages/pi-panel-bridge` submitting Stage 2 through the Worker's real IPC server.
 *
 * The end-to-end suite's scripted `pi` child runs this script instead of hand-rolling an IPC POST, so
 * the code that turns a `422` into `isError: true` is the real L1 extension — the same
 * `submit_stage2_explore` / `submit_stage2_compare` tools `docs/specs/m6-agent-plugins.md` describes,
 * registered by the extension factory from the session's `PANEL_*` environment, over the same
 * `PanelIpcClient` transport. `packages/pi-panel-bridge`'s own suite proves the mapping against a fake
 * Worker; this proves it against `panel_worker::local_ipc` with the production sanitizer. The factory
 * and the host double live in `./host.ts`, shared with `./tool_call_gate.ts`, the hook leg.
 *
 * Input on stdin: `{"tool": "submit_stage2_explore", "params": {...}}`.
 * Output on stdout: the tool result, flattened —
 * `{"isError": true, "accepted": false, "text": "...", "violations": [...], "response": ...}`.
 *
 * The process inherits `PANEL_PROFILE`, `PANEL_SESSION_ID`, `PANEL_IPC_URL` and `PANEL_IPC_TOKEN` from
 * the scripted agent, which is exactly how `pi` would load the extension.
 */
import { readFileSync } from "node:fs";

import { loadBridge } from "./host.ts";
import type { ToolDefinition } from "../../../../packages/pi-panel-bridge/src/pi-api.ts";

/** What one tool execution may return. */
interface ToolResult {
  readonly isError?: boolean;
  readonly content?: readonly { readonly type: string; readonly text?: string }[];
  readonly details?: {
    readonly accepted?: boolean;
    readonly response?: unknown;
    readonly violations?: readonly unknown[];
  };
}

/** The request this script is handed on stdin. */
interface BridgeRequest {
  readonly tool: string;
  readonly params: Record<string, unknown>;
}

const request: BridgeRequest = JSON.parse(readFileSync(0, "utf8"));
const registered = loadBridge();

const tool: ToolDefinition | undefined = registered.tools.get(request.tool);
if (tool === undefined) {
  throw new Error(
    `the bridge registered ${JSON.stringify([...registered.tools.keys()])} for PANEL_PROFILE=${String(
      process.env["PANEL_PROFILE"],
    )}, so ${request.tool} is not available in this session`,
  );
}

// The five-argument `execute` signature is `pi`'s: a tool call id, the model's arguments, an abort
// signal, the streaming-update callback and the extension context. A submission uses none of the last
// three, which is exactly how a synchronous tool behaves inside a real session.
const result = (await tool.execute(
  "bridge-call-1",
  request.params,
  undefined,
  undefined,
  undefined as never,
)) as ToolResult;
const violations = result.details?.violations ?? [];
process.stdout.write(
  `${JSON.stringify({
    isError: result.isError === true,
    accepted: result.details?.accepted === true,
    text: (result.content ?? [])
      .map((part) => (part.type === "text" ? (part.text ?? "") : ""))
      .join("\n")
      .trim(),
    violations,
    response: result.details?.response ?? null,
  })}\n`,
);
