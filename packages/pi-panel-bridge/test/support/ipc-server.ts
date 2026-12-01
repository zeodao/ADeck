// A real loopback IPC server for the bridge tests.
//
// The L1 seam in `docs/specs/m6-agent-plugins.md` §Testing is "the extension's tools and hooks
// driven end-to-end over HTTP against a real local server on `127.0.0.1`", not a mocked client. This
// helper is that server: it records exactly what the bridge sent (path, `X-Panel-Ipc-Token`, parsed
// body) and answers from a responder the test supplies, so a test can assert both directions.

import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";

/** One request the bridge made, as the server saw it. */
export interface RecordedRequest {
  readonly path: string;
  readonly token: string | undefined;
  readonly body: unknown;
}

/** What the fake Worker answers with. */
export interface FakeResponse {
  readonly status: number;
  readonly body: unknown;
}

/** The Worker's answer, given the request it just received. */
export type Responder = (request: RecordedRequest) => FakeResponse | Promise<FakeResponse>;

/** A loopback stand-in for `panel-worker`'s `local_ipc` endpoints. */
export class FakeIpcServer {
  readonly baseUrl: string;
  readonly requests: RecordedRequest[] = [];

  private readonly server: Server;

  private constructor(server: Server, baseUrl: string) {
    this.server = server;
    this.baseUrl = baseUrl;
  }

  /** Binds `127.0.0.1:0` and answers every request through `responder`. */
  static async start(responder: Responder): Promise<FakeIpcServer> {
    let created: FakeIpcServer | undefined;
    const server = createServer((request, response) => {
      const chunks: Buffer[] = [];
      request.on("data", (chunk: Buffer) => chunks.push(chunk));
      request.on("end", () => {
        const recorded: RecordedRequest = {
          path: request.url ?? "",
          token: headerValue(request.headers["x-panel-ipc-token"]),
          body: parseBody(Buffer.concat(chunks).toString("utf8")),
        };
        created?.requests.push(recorded);
        void Promise.resolve(responder(recorded)).then((answer) => {
          const payload = JSON.stringify(answer.body);
          response.writeHead(answer.status, { "content-type": "application/json" });
          response.end(payload);
        });
      });
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const address = server.address() as AddressInfo;
    created = new FakeIpcServer(server, `http://127.0.0.1:${address.port}`);
    return created;
  }

  /** Every request recorded for one endpoint. */
  requestsTo(path: string): readonly RecordedRequest[] {
    return this.requests.filter((request) => request.path === path);
  }

  /** Stops listening; every test that starts a server must call this. */
  async stop(): Promise<void> {
    await new Promise<void>((resolve, reject) => {
      this.server.close((error) => (error ? reject(error) : resolve()));
    });
  }
}

/** A `127.0.0.1` base URL with nothing listening on the port, for transport-failure cases. */
export async function unusedLoopbackUrl(): Promise<string> {
  const server = createServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  await new Promise<void>((resolve) => server.close(() => resolve()));
  return `http://127.0.0.1:${address.port}`;
}

function headerValue(header: string | string[] | undefined): string | undefined {
  if (Array.isArray(header)) {
    return header[0];
  }
  return header;
}

function parseBody(raw: string): unknown {
  if (raw.length === 0) {
    return undefined;
  }
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return raw;
  }
}
