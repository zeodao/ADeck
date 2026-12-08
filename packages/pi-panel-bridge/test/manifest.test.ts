// The `pi` extension manifest (P0-1).
//
// `pi@1.7.0` finds an extension package through `package.json`'s `pi.extensions` field: its loader
// (`dist/core/extensions/loader.js::resolveExtensionEntries`) reads that manifest *first* and, for
// every declared entry, resolves it against the package directory. A package that only ships
// `src/index.ts` and declares nothing is loaded by accident, if at all, and `--extension <dir>`
// against it is not the contract `PiDriver` relies on (`panel-worker::drivers::pi`).
//
// So this test asserts two separate things at the loader's own seam: the manifest exists and names a
// real entry file, and `@earendil-works/pi-coding-agent`'s real loader — not a harness — discovers
// and loads this package without a single error, with the bridge's tools and hooks registered.

import assert from "node:assert/strict";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { after, before, test } from "node:test";

import { discoverAndLoadExtensions } from "@earendil-works/pi-coding-agent";

/** The package under test: this file lives in `<package>/test`. */
const PACKAGE_DIR = resolve(import.meta.dirname, "..");

interface PackageManifest {
  readonly pi?: { readonly extensions?: readonly string[] };
}

function readManifest(): PackageManifest {
  return JSON.parse(readFileSync(join(PACKAGE_DIR, "package.json"), "utf8")) as PackageManifest;
}

let scratch: string;
before(async () => {
  scratch = await mkdtemp(join(tmpdir(), "pi-panel-bridge-manifest-"));
});
after(async () => {
  await rm(scratch, { recursive: true, force: true });
});

test("the package declares the pi extension manifest and it names a real entry file", () => {
  const entries = readManifest().pi?.extensions ?? [];

  assert.deepEqual([...entries], ["./src/index.ts"], "pi@1.7.0 reads `pi.extensions` from package.json");
  for (const entry of entries) {
    const absolute = resolve(PACKAGE_DIR, entry);
    assert.equal(absolute, join(PACKAGE_DIR, "src/index.ts"));
    assert.equal(existsSync(absolute), true, `the declared extension entry ${entry} must exist`);
  }
});

test("the real pi@1.7.0 extension loader discovers and loads the package cleanly", async () => {
  // An implement_flow_orchestrator session, because that is the profile that registers
  // `ask_human_decision` and lifecycle hooks: it proves the factory actually ran rather than merely
  // parsed.
  const saved = { ...process.env };
  Object.assign(process.env, {
    HOME: scratch,
    PANEL_PROFILE: "implement_flow_orchestrator",
    PANEL_SESSION_ID: "sess-manifest-1",
    PANEL_IPC_URL: "http://127.0.0.1:1",
    PANEL_IPC_TOKEN: "tok-abc",
  });
  delete process.env.PANEL_BRIEF_ID;
  delete process.env.PANEL_TICKET_ID;
  delete process.env.PANEL_ORCHESTRATOR_PID;
  delete process.env.PI_SUBAGENT_CHILD;

  try {
    const result = await discoverAndLoadExtensions([PACKAGE_DIR], scratch, scratch);

    assert.deepEqual(result.errors, [], "the loader must report no error for the package");
    assert.equal(result.extensions.length, 1, "exactly one extension is discovered");

    const [extension] = result.extensions;
    assert.equal(
      realpathSync(extension?.resolvedPath ?? extension?.path ?? ""),
      realpathSync(join(PACKAGE_DIR, "src/index.ts")),
      "the entry the loader loaded is the one the manifest declares",
    );

    assert.deepEqual([...(extension?.tools.keys() ?? [])], ["ask_human_decision"]);
    const hooks = [...(extension?.handlers.keys() ?? [])];
    assert.equal(hooks.includes("tool_call"), false, "legacy tool_call guard hook must be removed per ADR-0014");
    for (const hook of ["session_start", "agent_start", "session_shutdown"]) {
      assert.ok(hooks.includes(hook), `the loaded extension must register ${hook}: saw ${hooks.join(", ")}`);
    }
  } finally {
    process.env = saved;
  }
});
