import { fileURLToPath } from "node:url";

import { defineConfig } from "vitest/config";

// The console leg's seam: `panel-web`'s real `sse_store` + `PanelClient` over a real HTTP/SSE
// connection to a `panel-hub` process this suite boots — the counterpart of the Rust scenarios, which
// drive the same Hub from the Worker's side.

const webSrc = fileURLToPath(new URL("../../../packages/panel-web/src", import.meta.url));

export default defineConfig({
  resolve: {
    alias: { "panel-web-src": webSrc },
  },
  test: {
    // One real Hub process, one console store: the file runs its own sequence.
    fileParallelism: false,
    testTimeout: 120_000,
    hookTimeout: 180_000,
  },
});
