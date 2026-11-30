/**
 * A real SSE client for Node, implementing the slice of `EventSource` the console store uses.
 *
 * `node:eventsource` is not a Node built-in, and a fake would not prove anything about the wire, so
 * this is a small HTTP client: it fetches the Hub's stream, parses the SSE framing (`event:` /
 * `data:` records separated by a blank line), and dispatches each record to the store's listeners.
 * Failure surfaces through `onerror`, which is exactly what a browser's `EventSource` does when the
 * socket drops — the store's reconnect path is then the production one.
 */
import type { EventSourceLike } from "panel-web-src/api/sse_store";

/** Headers the console's session needs on the stream request. */
export interface SseTransportOptions {
  /** Cookie header carrying the console's session. */
  cookie: string;
  /** Called when a record arrives. */
  onOpen?: () => void;
}

/** One live stream. */
export class FetchEventSource implements EventSourceLike {
  onerror: ((event?: unknown) => void) | null = null;
  onopen: ((event?: unknown) => void) | null = null;
  private readonly listeners = new Map<string, ((event: { data: string }) => void)[]>();
  private readonly controller = new AbortController();
  private closed = false;

  constructor(url: string, options: SseTransportOptions) {
    void this.run(url, options);
  }

  addEventListener(name: string, listener: (event: { data: string }) => void): void {
    const existing = this.listeners.get(name) ?? [];
    existing.push(listener);
    this.listeners.set(name, existing);
  }

  close(): void {
    this.closed = true;
    this.controller.abort();
  }

  private async run(url: string, options: SseTransportOptions): Promise<void> {
    try {
      const response = await fetch(url, {
        headers: { accept: "text/event-stream", cookie: options.cookie },
        signal: this.controller.signal,
      });
      if (!response.ok || response.body === null) {
        this.onerror?.({ status: response.status });
        return;
      }
      this.onopen?.();
      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let boundary = buffer.indexOf("\n\n");
        while (boundary >= 0) {
          const record = buffer.slice(0, boundary);
          buffer = buffer.slice(boundary + 2);
          this.dispatch(record);
          boundary = buffer.indexOf("\n\n");
        }
      }
      if (!this.closed) this.onerror?.({ reason: "stream closed" });
    } catch (error) {
      if (!this.closed) this.onerror?.(error);
    }
  }

  private dispatch(record: string): void {
    let name = "message";
    const data: string[] = [];
    for (const line of record.split("\n")) {
      if (line.startsWith("event:")) name = line.slice("event:".length).trim();
      else if (line.startsWith("data:")) data.push(line.slice("data:".length).trimStart());
    }
    if (data.length === 0) return;
    for (const listener of this.listeners.get(name) ?? []) {
      listener({ data: data.join("\n") });
    }
  }
}
