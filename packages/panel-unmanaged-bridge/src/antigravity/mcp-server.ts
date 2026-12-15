import { randomUUID } from "node:crypto";
import { basename } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

import {
  discoverIpcCoordinates,
  executeAskHumanDecision,
  executeNotifyHuman,
  type IpcCoordinates,
  postIpc,
} from "../transport.ts";

export interface McpServerOptions {
  readonly env?: NodeJS.ProcessEnv;
  readonly homeDir?: string;
  readonly cwd?: string;
  readonly parentPid?: number;
  readonly retryDelayMs?: number;
}

interface JsonRpcRequest {
  readonly jsonrpc?: string;
  readonly id?: unknown;
  readonly method?: string;
  readonly params?: Record<string, unknown>;
}

export class AntigravityMcpServer {
  private readonly env: NodeJS.ProcessEnv;
  private readonly homeDir: string | undefined;
  private readonly cwd: string;
  private readonly parentPid: number;
  private readonly retryDelayMs: number;
  private readonly sessionId: string;
  private readonly sessionLabel: string;
  private seqId = 0;

  constructor(options: McpServerOptions = {}) {
    this.env = options.env ?? process.env;
    this.homeDir = options.homeDir;
    this.cwd = options.cwd ?? process.cwd();
    this.parentPid = options.parentPid ?? process.ppid;
    this.retryDelayMs = options.retryDelayMs ?? 300;
    this.sessionId = `agy-${randomUUID()}`;
    this.sessionLabel = basename(this.cwd) || "antigravity";
  }

  private coords(): IpcCoordinates | undefined {
    return discoverIpcCoordinates(this.env, this.homeDir);
  }

  async reportState(state: "starting" | "running" | "awaiting_human" | "completed"): Promise<void> {
    const coords = this.coords();
    if (!coords) {
      return;
    }
    this.seqId += 1;
    await postIpc(coords, "/ipc/v1/unmanaged/heartbeat", "unmanaged_heartbeat", {
      session_id: this.sessionId,
      agent_kind: "antigravity",
      pid: this.parentPid,
      cwd: this.cwd,
      session_label: this.sessionLabel,
      state,
      active_tool: null,
      seq_id: this.seqId,
      reported_at_ms: Date.now(),
    });
  }

  async handleRequest(req: JsonRpcRequest): Promise<unknown | undefined> {
    if (req.id === undefined || req.id === null) {
      // Notification (e.g. notifications/initialized) — no response.
      return undefined;
    }

    switch (req.method) {
      case "initialize":
        return {
          jsonrpc: "2.0",
          id: req.id,
          result: {
            protocolVersion: "2024-11-05",
            capabilities: { tools: {} },
            serverInfo: { name: "panel-bridge", version: "0.1.0" },
          },
        };
      case "tools/list":
        return {
          jsonrpc: "2.0",
          id: req.id,
          result: {
            tools: [
              {
                name: "ask_human_decision",
                description:
                  "Ask the Commander a structured decision in Attention Inbox and wait for the answer.",
                inputSchema: {
                  type: "object",
                  required: ["question", "options", "recommended_option", "context"],
                  properties: {
                    question: { type: "string" },
                    options: { type: "array", items: { type: "string" }, minItems: 1 },
                    recommended_option: { type: "string" },
                    context: { type: "string" },
                  },
                },
              },
              {
                name: "notify_human",
                description:
                  "Send a non-blocking notification card to the Commander's Attention Inbox.",
                inputSchema: {
                  type: "object",
                  required: ["title", "message"],
                  properties: {
                    title: { type: "string" },
                    message: { type: "string" },
                  },
                },
              },
            ],
          },
        };
      case "tools/call": {
        const params = req.params ?? {};
        const name = String(params.name ?? "");
        const args = (params.arguments as Record<string, unknown> | undefined) ?? {};
        if (name === "ask_human_decision") {
          await this.reportState("awaiting_human");
          const result = await executeAskHumanDecision(this.coords(), {
            sessionId: this.sessionId,
            agentKind: "antigravity",
            cwd: this.cwd,
            sessionLabel: this.sessionLabel,
            question: String(args.question ?? ""),
            options: Array.isArray(args.options) ? args.options.map(String) : [],
            recommended_option: String(args.recommended_option ?? ""),
            context: String(args.context ?? ""),
            retryDelayMs: this.retryDelayMs,
            resolveCoords: () => this.coords(),
          });
          await this.reportState("running");
          return {
            jsonrpc: "2.0",
            id: req.id,
            result: {
              content: [{ type: "text", text: result.text }],
              isError: result.isError,
            },
          };
        }
        if (name === "notify_human") {
          const result = await executeNotifyHuman(this.coords(), {
            sessionId: this.sessionId,
            agentKind: "antigravity",
            cwd: this.cwd,
            sessionLabel: this.sessionLabel,
            title: String(args.title ?? ""),
            message: String(args.message ?? ""),
          });
          return {
            jsonrpc: "2.0",
            id: req.id,
            result: {
              content: [{ type: "text", text: result.text }],
              isError: result.isError,
            },
          };
        }
        return {
          jsonrpc: "2.0",
          id: req.id,
          error: { code: -32601, message: `Unknown tool: ${name}` },
        };
      }
      default:
        return {
          jsonrpc: "2.0",
          id: req.id,
          error: { code: -32601, message: `Method not found: ${req.method ?? ""}` },
        };
    }
  }
}

export async function runStdioMcpServer(): Promise<void> {
  const server = new AntigravityMcpServer();
  await server.reportState("starting");

  const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
  const shutdown = async () => {
    await server.reportState("completed");
    process.exit(0);
  };
  process.on("SIGINT", () => void shutdown());
  process.on("SIGTERM", () => void shutdown());

  for await (const line of rl) {
    const trimmed = line.trim();
    if (!trimmed) {
      continue;
    }
    try {
      const req = JSON.parse(trimmed) as JsonRpcRequest;
      const resp = await server.handleRequest(req);
      if (resp !== undefined) {
        process.stdout.write(`${JSON.stringify(resp)}\n`);
      }
    } catch (err) {
      process.stdout.write(
        `${JSON.stringify({
          jsonrpc: "2.0",
          id: null,
          error: { code: -32700, message: err instanceof Error ? err.message : "Parse error" },
        })}\n`,
      );
    }
  }
  await server.reportState("completed");
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  void runStdioMcpServer();
}
