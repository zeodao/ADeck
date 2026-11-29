import { defineConfig } from "vitest/config";

// The console's highest-level seam (docs/specs/m5-panel-web.md §Testing Decisions §1): views plus
// the real `sse_store`/`client` over a deterministic Mock REST + SSE transport, under jsdom.
export default defineConfig({
  test: {
    environment: "jsdom",
    include: ["test/**/*.test.{ts,tsx}"],
    setupFiles: ["test/setup.ts"],
    restoreMocks: true,
  },
});
