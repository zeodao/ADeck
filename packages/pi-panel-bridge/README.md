# `pi-panel-bridge` (M6-L1)

The `pi` extension the control plane loads into every coding-agent session
(`docs/specs/m6-agent-plugins.md`, `GLOSSARY.md` §1 *L1 Agent Bridge Extension*).

It does two things, and exactly one of them per session:

| Session | What the extension does |
| :--- | :--- |
| **Managed** (`PANEL_SESSION_ID` set, spawned by `panel-worker`'s `PiDriver`) | Injects the tools the `PANEL_PROFILE` allows, validates Stage 2 submissions in-turn, and blocks out-of-bounds writes / Tier 2 commands in `pi.on("tool_call")`. **Emits no telemetry** — `pi --mode rpc` is the sole lifecycle channel. |
| **Unmanaged** (`PANEL_SESSION_ID` absent, a developer's own terminal) | Registers no control-plane tools and no `tool_call` hook; reports the session's life to `POST /ipc/v1/unmanaged/heartbeat` so `FleetMonitor` shows it. |

## Profile → tool set

* `stage2_explore` — `git_ro_query`, `submit_stage2_explore`
* `stage2_compare` — `git_ro_query`, `submit_stage2_compare`
* `stage3_ticket` — `ask_human_decision`, plus the `tool_call` guard

## In-turn self-repair

`submit_stage2_explore` / `submit_stage2_compare` `POST` to `local_ipc` inside `execute()`. A
`422 Unprocessable Entity` becomes `{ isError: true, content: [...] }` naming every violation's
`field_path`, `message` and `remediation_hint` (one line each, `[source] field_path: message (Hint:
…)`), so the agent repairs the artifact and calls the tool again in the same turn instead of losing
its exploration context to a process restart.

## Boundaries

* `git_ro_query` — subcommands `status`, `log`, `show`, `diff`, `ls-files`, `blame` only, via
  `execFile("git", ["--no-pager", …])` (no shell). Flags that write, spawn, reconfigure or relocate
  git are refused, as is any argument that resolves outside the worktree.
* `tool_call` — `write`/`edit` targets are resolved with `path.resolve(cwd, target)` and matched
  against `PANEL_OWNED_PATHS` by the same matcher Phase A uses (`src/owned-paths.ts`, a port of
  `panel-worker/src/owned_paths.rs`). High-risk `bash` commands are asked about at
  `POST /ipc/v1/tier2/gate-check`, and are **blocked when the gate cannot be consulted**.
* The IPC token travels as `X-Panel-Ipc-Token` on every request.

## Development

```bash
pnpm install                 # from the repository root
pnpm --filter pi-panel-bridge typecheck
pnpm --filter pi-panel-bridge test
```

Load it into `pi` directly from source (`pi` uses jiti, so no build step):

```bash
pi --extension ./packages/pi-panel-bridge/src/index.ts
```

Tests run the real `execute()`/hook code against a real loopback HTTP server
(`test/support/ipc-server.ts`) — the seam the module spec asks for — and against a real temporary Git
repository for `git_ro_query`. Nothing mocks the transport, and rejected `git_ro_query` arguments are
asserted to never spawn a process.
