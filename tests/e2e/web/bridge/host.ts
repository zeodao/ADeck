/**
 * The `pi` host double both bridge entry points load the extension into.
 *
 * `packages/pi-panel-bridge`'s factory takes an `ExtensionAPI`: it *registers* tools and *subscribes*
 * to lifecycle/hook events. A scripted agent has no model and no UI, so the double records both
 * registers instead of showing them to anyone — which is what lets `submit_stage2.ts` execute one
 * registered tool and `tool_call_gate.ts` execute one registered hook, both through the shipped
 * factory and the session's own `PANEL_*` environment.
 *
 * One file for both entry points: the double is the seam a second copy would drift at, the same way
 * the extension itself must not drift from the Worker's own policy.
 */
import piPanelBridge from "../../../../packages/pi-panel-bridge/src/index.ts";
import type { BridgeHost, ToolDefinition } from "../../../../packages/pi-panel-bridge/src/pi-api.ts";

/** One subscription the extension made with `api.on(event, handler)`. */
export type BridgeHandler = (...args: never[]) => unknown;

/** What one loaded extension registration looks like. */
export interface LoadedBridge {
  /** The tools the extension registered, by name. */
  readonly tools: Map<string, ToolDefinition>;
  /** The handlers the extension subscribed, by event name (lifecycle, `tool_call`, …). */
  readonly handlers: Map<string, BridgeHandler[]>;
}

/**
 * Load the real extension the way `pi` does: with this process's environment and working directory.
 *
 * `env`/`cwd` are forwarded, not invented — `PANEL_PROFILE`, `PANEL_SESSION_ID`, `PANEL_OWNED_PATHS`,
 * `PANEL_IPC_URL` and `PANEL_IPC_TOKEN` are what `panel-worker`'s `PiDriver` injected into this child.
 */
export function loadBridge(options: { env?: NodeJS.ProcessEnv; cwd?: string } = {}): LoadedBridge {
  const tools = new Map<string, ToolDefinition>();
  const handlers = new Map<string, BridgeHandler[]>();
  const api: BridgeHost = {
    on: (event, handler) => {
      const bucket = handlers.get(event) ?? [];
      bucket.push(handler as BridgeHandler);
      handlers.set(event, bucket);
      return () => {
        const current = handlers.get(event) ?? [];
        handlers.set(
          event,
          current.filter((candidate) => candidate !== handler),
        );
      };
    },
    registerTool: (tool) => {
      tools.set(tool.name, tool as ToolDefinition);
    },
  };
  piPanelBridge(api, {
    env: options.env ?? process.env,
    ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
  });
  return { tools, handlers };
}
