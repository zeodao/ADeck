// The slice of `@earendil-works/pi-coding-agent`'s extension API this bridge uses.
//
// The host type is deliberately a `Pick`: the bridge only needs `pi.on()` and `pi.registerTool()`,
// and narrowing the parameter type keeps a test harness honest (it can implement the handful of
// methods the bridge actually calls) while remaining assignable to the package's `ExtensionFactory`
// — a factory whose parameter is a *supertype* of `ExtensionAPI` still satisfies it.
//
// Verified against `@earendil-works/pi-coding-agent@1.7.0` (`dist/core/extensions/types.d.ts`), which
// is the version pinned in `package.json`; `tool` shapes, the `tool_call` result and the lifecycle
// event names below are that package's own declarations, not a paraphrase.

import type {
  AgentToolResult,
  ExtensionAPI,
  ToolCallEvent,
  ToolCallEventResult,
  ToolDefinition,
} from "@earendil-works/pi-coding-agent";

/** What the extension factory is handed: the `ExtensionAPI` surfaces the bridge registers on. */
export type BridgeHost = Pick<ExtensionAPI, "on" | "registerTool"> &
  Partial<Pick<ExtensionAPI, "sendUserMessage">>;

/** A tool result; `isError: true` is how in-turn self-repair reaches the model. */
export type ToolExecutionResult<TDetails = unknown> = AgentToolResult<TDetails>;

export type { ToolCallEvent, ToolCallEventResult, ToolDefinition };
