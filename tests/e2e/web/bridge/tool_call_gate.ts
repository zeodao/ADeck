/**
 * The L1 boundary leg: `packages/pi-panel-bridge`'s `tool_call` hook judging one write.
 *
 * `pi` fires `tool_call` *before* a tool executes and honours a `{block: true}` verdict by not
 * executing the call. The scripted agent has no `pi` host loop, so this entry point stands in for
 * exactly that beat: it loads the shipped extension through the shared host double
 * (`./host.ts`), takes the `tool_call` handler the extension subscribed, hands it the event a
 * `write` call would carry, and prints the verdict. The decision — the
 * `pathIsOwned(config.ownedPaths, …)` check against `PANEL_OWNED_PATHS` — is the extension's, not
 * the harness's, which is the point.
 *
 * Input on stdin: `{"toolName": "write", "input": {"path": "…", "content": "…"}}`.
 * Output on stdout: `{"blocked": true|false, "reason": "…", "ownedPaths": ["…"]}`.
 *
 * The process inherits `PANEL_PROFILE`, `PANEL_SESSION_ID`, `PANEL_TICKET_ID`, `PANEL_OWNED_PATHS`,
 * `PANEL_IPC_URL` and `PANEL_IPC_TOKEN` from the scripted agent.
 */
import { readFileSync } from "node:fs";

import { loadBridge } from "./host.ts";
import { loadBridgeConfig } from "../../../../packages/pi-panel-bridge/src/config.ts";
import type { ToolCallEvent, ToolCallEventResult } from "../../../../packages/pi-panel-bridge/src/pi-api.ts";

/** The call this script is asked to judge. */
interface GateRequest {
  readonly toolName: string;
  readonly input: Record<string, unknown>;
}

const request: GateRequest = JSON.parse(readFileSync(0, "utf8"));
const loaded = loadBridge();
const config = loadBridgeConfig(process.env, { cwd: process.cwd() });

const handlers = loaded.handlers.get("tool_call") ?? [];
if (handlers.length === 0) {
  throw new Error(
    `the bridge registered no tool_call hook for PANEL_PROFILE=${String(process.env["PANEL_PROFILE"])}, so a write in this session is unchecked`,
  );
}

// The extension's own event shape, one `write` call. `pi` passes the event as-is; the hook reads
// `toolName` and `input` and ignores the id.
const event = {
  type: "tool_call",
  toolCallId: "gate-call-1",
  toolName: request.toolName,
  input: request.input,
} as unknown as ToolCallEvent;

let verdict: ToolCallEventResult | undefined;
for (const handler of handlers) {
  // Later hooks see earlier mutations and the first block wins, which is `pi`'s documented order.
  const result = (await handler(event as never)) as ToolCallEventResult | undefined;
  if (result?.block === true) {
    verdict = result;
    break;
  }
  verdict = result;
}

process.stdout.write(
  `${JSON.stringify({
    blocked: verdict?.block === true,
    reason: verdict?.reason ?? "",
    ownedPaths: [...config.ownedPaths],
  })}\n`,
);
