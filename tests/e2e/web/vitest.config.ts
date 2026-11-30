import { fileURLToPath } from "node:url";

import { defineConfig } from "vitest/config";

const webSrc = fileURLToPath(new URL("../../../packages/panel-web/src", import.meta.url));

export default defineConfig({
  resolve: {
    alias: { "@panel/web": webSrc },
  },
  test: {
    // One real Hub process, one console store: the file runs its own sequence.
    fileParallelism: false,
    testTimeout: 120_000,
    hookTimeout: 180_000,
  },
});
