import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

const PROTOCOL_DTS_PATH = fileURLToPath(
  new URL("../../schemas/typescript/panel-protocol.d.ts", import.meta.url),
);
const REPO_ROOT = fileURLToPath(new URL("../..", import.meta.url));
const VIRTUAL_PROTOCOL_ID = "\0panel-protocol-constants";

/**
 * Exposes M1's generated `CARD_OPTION_*` constants from `schemas/typescript/panel-protocol.d.ts`
 * as a runtime ES module so `panel-web` consumes the Rust-exported wire values directly without
 * redeclaring raw option strings (ADR-0008 §7).
 */
function panelProtocolConstantsPlugin(): Plugin {
  return {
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
      this.addWatchFile(PROTOCOL_DTS_PATH);
      const source = readFileSync(PROTOCOL_DTS_PATH, "utf8");
      const lines = source
        .split("\n")
        .filter((line) => /^export const CARD_OPTION_[A-Z0-9_]+\s*=\s*"[^"]+";$/.test(line.trim()));
      return `${lines.join("\n")}\n`;
    },
  };
}

const hubTarget = process.env["PANEL_HUB_URL"] ?? "http://127.0.0.1:8080";
const webHost = process.env["PANEL_WEB_HOST"] || "127.0.0.1";
const rawWebPort = process.env["PANEL_WEB_PORT"];
const webPort = rawWebPort ? Number.parseInt(rawWebPort, 10) : 4173;
if (!Number.isInteger(webPort) || webPort < 1 || webPort > 65535) {
  throw new Error(`Invalid PANEL_WEB_PORT: ${rawWebPort}`);
}
const tlsCertPath = process.env["PANEL_DEV_TLS_CERT"];
const tlsKeyPath = process.env["PANEL_DEV_TLS_KEY"];
const rawAllowedHosts = process.env["PANEL_WEB_ALLOWED_HOSTS"]?.trim();
const allowedHosts: string[] | true | undefined = rawAllowedHosts
  ? rawAllowedHosts === "true" || rawAllowedHosts === "*"
    ? true
    : rawAllowedHosts
        .split(",")
        .map((host) => host.trim())
        .filter(Boolean)
  : undefined;
const httpsConfig =
  tlsCertPath && tlsKeyPath
    ? {
        cert: readFileSync(resolve(REPO_ROOT, tlsCertPath)),
        key: readFileSync(resolve(REPO_ROOT, tlsKeyPath)),
      }
    : undefined;

export default defineConfig({
  plugins: [tailwindcss(), react(), panelProtocolConstantsPlugin()],
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
  server: {
    host: webHost,
    port: webPort,
    strictPort: true,
    ...(allowedHosts !== undefined ? { allowedHosts } : {}),
    ...(httpsConfig ? { https: httpsConfig } : {}),
    proxy: {
      "/api": {
        target: hubTarget,
        changeOrigin: true,
      },
    },
  },
  preview: {
    host: webHost,
    port: webPort,
    strictPort: true,
  },
});
