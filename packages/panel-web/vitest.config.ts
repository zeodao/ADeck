import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { defineConfig } from "vitest/config";

const PROTOCOL_DTS_PATH = fileURLToPath(
  new URL("../../schemas/typescript/panel-protocol.d.ts", import.meta.url),
);
const VIRTUAL_PROTOCOL_ID = "\0panel-protocol-constants";

// The console's highest-level seam (docs/specs/m5-panel-web.md §Testing Decisions §1): views plus
// the real `sse_store`/`client` over a deterministic Mock REST + SSE transport, under jsdom.
export default defineConfig({
  plugins: [
    {
      name: "panel-protocol-constants",
      enforce: "pre",
      resolveId(source, importer) {
        if (
          source.endsWith("schemas/typescript/panel-protocol") ||
          source.endsWith("schemas/typescript/panel-protocol.d.ts")
        ) {
          return VIRTUAL_PROTOCOL_ID;
        }
        if (importer && source.includes("panel-protocol")) {
          const candidate = resolve(importer, "..", source);
          if (
            candidate === PROTOCOL_DTS_PATH ||
            `${candidate}.d.ts` === PROTOCOL_DTS_PATH
          ) {
            return VIRTUAL_PROTOCOL_ID;
          }
        }
        return null;
      },
      load(id) {
        if (id !== VIRTUAL_PROTOCOL_ID) return null;
        const source = readFileSync(PROTOCOL_DTS_PATH, "utf8");
        const lines = source
          .split("\n")
          .filter((line) =>
            /^export const CARD_OPTION_[A-Z0-9_]+\s*=\s*"[^"]+";$/.test(line.trim()),
          );
        return `${lines.join("\n")}\n`;
      },
    },
  ],
  test: {
    environment: "jsdom",
    include: ["test/**/*.test.{ts,tsx}"],
    setupFiles: ["test/setup.ts"],
    restoreMocks: true,
  },
});
