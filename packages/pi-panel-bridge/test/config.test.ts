// What the extension reads out of its environment, including the zero-config unmanaged discovery
// (P1-8).
//
// A managed session is told everything by `panel-worker`'s `PiDriver` (`PANEL_IPC_URL` /
// `PANEL_IPC_TOKEN` / `PANEL_SESSION_ID` / …). A developer's own `pi` is told nothing, so
// `local_ipc` publishes the loopback address and the token under `~/.panel/` (`ipc.addr`,
// `ipc.token`) and the bridge reads them back. Both halves have to degrade quietly: a terminal with
// no Worker running is a normal terminal, not a broken one.

import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import {
  PANEL_BRIEF_ID_ENV,
  PANEL_ORCHESTRATOR_PID_ENV,
  PI_SUBAGENT_CHILD_ENV,
  loadBridgeConfig,
  panelIpcPaths,
} from "../src/config.ts";

let home: string;
before(async () => {
  home = await mkdtemp(join(tmpdir(), "pi-panel-bridge-home-"));
});
after(async () => {
  await rm(home, { recursive: true, force: true });
});

/** A fresh home directory, so one test's `~/.panel` cannot leak into another's. */
async function freshHome(name: string): Promise<string> {
  const dir = join(home, name);
  await mkdir(dir, { recursive: true });
  return dir;
}

async function publishPanelFiles(
  homeDir: string,
  addr: string | undefined,
  token: string | undefined,
): Promise<void> {
  const paths = panelIpcPaths(homeDir);
  await mkdir(join(homeDir, ".panel"), { recursive: true });
  if (addr !== undefined) {
    await writeFile(paths.addrFile, `${addr}\n`, "utf8");
  }
  if (token !== undefined) {
    await writeFile(paths.tokenFile, `${token}\n`, "utf8");
  }
}

test("the unmanaged IPC endpoint is discovered under ~/.panel when no PANEL_* variables exist", async () => {
  const homeDir = await freshHome("discovery");
  await publishPanelFiles(homeDir, "http://127.0.0.1:41337", "tok-from-file");

  const config = loadBridgeConfig({ HOME: homeDir }, { cwd: homeDir });

  assert.equal(config.sessionId, undefined, "no PANEL_SESSION_ID: this is an unmanaged session");
  assert.equal(config.ipcUrl, "http://127.0.0.1:41337");
  assert.equal(config.ipcToken, "tok-from-file");
});

test("a bare host:port written to ipc.addr is read as an http loopback base URL", async () => {
  const homeDir = await freshHome("bare-addr");
  await publishPanelFiles(homeDir, "127.0.0.1:41338", "tok-bare");

  const config = loadBridgeConfig({ HOME: homeDir }, { cwd: homeDir });

  assert.equal(config.ipcUrl, "http://127.0.0.1:41338", "the trailing newline and the missing scheme are both tolerated");
  assert.equal(config.ipcToken, "tok-bare");
});

test("a terminal with no ~/.panel files still loads, with no IPC endpoint", async () => {
  const homeDir = await freshHome("empty");
  const config = loadBridgeConfig({ HOME: homeDir }, { cwd: homeDir });

  assert.equal(config.ipcUrl, undefined);
  assert.equal(config.ipcToken, undefined);
});

test("a managed session takes its endpoint from the injected variables, never from ~/.panel", async () => {
  // `pi --mode rpc` drives a managed session; reading a developer's files there would point the
  // bridge at a Worker that does not own this session.
  const homeDir = await freshHome("managed");
  await publishPanelFiles(homeDir, "http://127.0.0.1:41339", "tok-from-file");

  const config = loadBridgeConfig(
    { HOME: homeDir, PANEL_SESSION_ID: "sess-managed-1", PANEL_PROFILE: "implement_flow_orchestrator" },
    { cwd: homeDir },
  );

  assert.equal(config.ipcUrl, undefined);
  assert.equal(config.ipcToken, undefined);
});

test("an explicitly injected endpoint wins over the published files", async () => {
  const homeDir = await freshHome("override");
  await publishPanelFiles(homeDir, "http://127.0.0.1:41340", "tok-from-file");

  const config = loadBridgeConfig(
    { HOME: homeDir, PANEL_IPC_URL: "http://127.0.0.1:41341/", PANEL_IPC_TOKEN: "tok-from-env" },
    { cwd: homeDir },
  );

  assert.equal(config.ipcUrl, "http://127.0.0.1:41341", "the trailing slash is stripped");
  assert.equal(config.ipcToken, "tok-from-env");
});

test("PANEL_BRIEF_ID reaches the bridge, because the Tier 2 gate scopes its waiter by brief", () => {
  assert.equal(PANEL_BRIEF_ID_ENV, "PANEL_BRIEF_ID");
  const config = loadBridgeConfig({ [PANEL_BRIEF_ID_ENV]: "brief-42" }, { cwd: home });

  assert.equal(config.briefId, "brief-42");
  assert.equal(loadBridgeConfig({}, { cwd: home }).briefId, undefined);
});

test("PANEL_PROFILE=implement_flow_orchestrator and subagent child isolation flags are parsed", () => {
  const orchestrator = loadBridgeConfig(
    {
      PANEL_PROFILE: "implement_flow_orchestrator",
      [PANEL_ORCHESTRATOR_PID_ENV]: "4242",
    },
    { cwd: home, pid: 4242 },
  );
  assert.equal(orchestrator.profile, "implement_flow_orchestrator");
  assert.equal(orchestrator.orchestratorPid, 4242);
  assert.equal(orchestrator.isSubagentChild, false);

  const pidMismatchChild = loadBridgeConfig(
    {
      PANEL_PROFILE: "implement_flow_orchestrator",
      [PANEL_ORCHESTRATOR_PID_ENV]: "4242",
    },
    { cwd: home, pid: 9999 },
  );
  assert.equal(pidMismatchChild.isSubagentChild, true);

  const envFlagChild = loadBridgeConfig(
    {
      PANEL_PROFILE: "implement_flow_orchestrator",
      [PANEL_ORCHESTRATOR_PID_ENV]: "4242",
      [PI_SUBAGENT_CHILD_ENV]: "1",
    },
    { cwd: home, pid: 4242 },
  );
  assert.equal(envFlagChild.isSubagentChild, true);
});

test("PANEL_PROFILE=stage2_grill is managed and defaults ownedPaths to brief doc allowlist", () => {
  const config = loadBridgeConfig(
    {
      PANEL_PROFILE: "stage2_grill",
      PANEL_BRIEF_ID: "brief_123",
    },
    { cwd: home },
  );
  assert.equal(config.profile, "stage2_grill");
  assert.deepEqual(config.ownedPaths, ["GLOSSARY.md", "docs/adr/**", ".scratch/brief_123/**"]);
});
