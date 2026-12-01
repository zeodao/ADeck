import { readFileSync } from "node:fs";

import { defineConfig } from "vite";

const hubTarget = process.env["PANEL_HUB_URL"] ?? "http://127.0.0.1:8080";
const tlsCertPath = process.env["PANEL_DEV_TLS_CERT"];
const tlsKeyPath = process.env["PANEL_DEV_TLS_KEY"];
const httpsConfig =
  tlsCertPath && tlsKeyPath
    ? {
        cert: readFileSync(tlsCertPath),
        key: readFileSync(tlsKeyPath),
      }
    : undefined;

export default defineConfig({
  server: {
    host: "127.0.0.1",
    port: 4173,
    strictPort: true,
    ...(httpsConfig ? { https: httpsConfig } : {}),
    proxy: {
      "/api": {
        target: hubTarget,
        changeOrigin: true,
      },
    },
  },
  preview: {
    host: "127.0.0.1",
    port: 4173,
    strictPort: true,
  },
});
