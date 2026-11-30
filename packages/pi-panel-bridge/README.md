# `pi-panel-bridge` (M6-L1)

The `pi` extension the control plane loads into every coding-agent session
(`docs/specs/m6-agent-plugins.md`, `GLOSSARY.md` §1 *L1 Agent Bridge Extension*).

It does two things, and exactly one of them per session:

| Session | What the extension does |
| :--- | :--- |
| **Managed** (`PANEL_SESSION_ID` set, spawned by `panel-worker`'s `PiDriver`) | Injects the tools the `PANEL_PROFILE` allows, validates Stage 2 submissions in-turn, and blocks out-of-bounds writes / Tier 2 commands in `pi.on("tool_call")`. **Emits no telemetry** — `pi --mode rpc` is the sole lifecycle channel. |
| **Unmanaged** (`PANEL_SESSION_ID` absent, a developer's own terminal) | Registers no control-plane tools and no `tool_call` hook; reports the session's life to `POST /ipc/v1/unmanaged/heartbeat` so `FleetMonitor` shows it. It needs no configuration: when `PANEL_IPC_URL`/`PANEL_IPC_TOKEN` are unset it reads the endpoint `local_ipc` publishes in `~/.panel/ipc.addr` and `~/.panel/ipc.token`, and degrades quietly to "nobody is watching this terminal" when they are absent. |

## Loading

`package.json` declares the extension manifest `pi` reads, so the package is discovered as itself
rather than by scanning a directory:

```json
{ "pi": { "extensions": ["./src/index.ts"] } }
```

`test/manifest.test.ts` loads the package through `@earendil-works/pi-coding-agent@1.7.0`'s real
`discoverAndLoadExtensions`, so the manifest, the entry file and the factory are all verified
against the host that will run them.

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

## Heartbeats (unmanaged sessions only)

`UnmanagedHeartbeatProbe` reports `session_id`, `cwd`, `state`, `active_tool`, a strictly increasing
`seq_id` and `reported_at_ms` — `cwd` on *every* report, because `FleetMonitor` renders it per
heartbeat. `stop()` clears the periodic timer and then **awaits** the final `"completed"` POST (with a
short bounded deadline) instead of firing and forgetting it: `pi` exits immediately after
`session_shutdown`, and a terminal state that never arrived would leave the session `running` in the
Fleet Monitor forever. A managed session sends none of this: `pi --mode rpc` is its only channel.

## Boundaries

* `git_ro_query` — subcommands `status`, `log`, `show`, `diff`, `ls-files`, `blame` only, via
  `execFile("git", […])` (no shell). Every invocation carries `--no-pager` and `--no-optional-locks`,
  and every diff-consuming subcommand additionally carries `--no-ext-diff` and `--no-textconv`: a
  repository's `.gitattributes`/`.git/config` can otherwise bind an external diff or a textconv
  filter to a path and have git run it just because a "read-only" query looked at a diff. Flags that
  write, spawn, reconfigure or relocate git (`--exec`, `--upload-pack`, `--receive-pack`, `--output`,
  `--config-env`, `--git-dir`, `--work-tree`) and flags that read a file the caller chose
  (`--contents`, `--exclude-from`, `--ignore-revs-file`, `--no-index`, `--ext-diff`, `--textconv`,
  `-X`) are refused. A subcommand's own options still work — `git blame -C`, `git diff -C`, `git log
  -c` — because arguments always land *after* the subcommand, where they are that subcommand's, not
  git's global `-c`/`-C`. Every path argument is resolved with `realpath` (on the target or its
  deepest existing parent), so a symlink inside the worktree cannot read a file outside it.
* `tool_call` — `write`/`edit` targets are resolved exactly the way `pi@1.7.0` resolves them (strip a
  leading `@`, expand `~`, convert a `file://` URL, then resolve against the session `cwd`) and then
  with `realpath`, and matched against `PANEL_OWNED_PATHS` by the same matcher Phase A uses
  (`src/owned-paths.ts`, a port of `panel-worker/src/owned_paths.rs`). An out-of-bounds write is
  **hard-denied immediately**: `owned_paths` is never held open for a human (`docs/adr/0013-…`).
* High-risk shell commands (`bash`, `powershell`, …) are asked about at
  `POST /ipc/v1/tier2/gate-check`, with a client deadline of 660 s so the Worker may hold the call
  open while the Commander decides; `allow` lets the live call proceed in place, and `block`,
  `deny`, a timeout or an unreachable gate blocks it — the hook never fails open. The command is
  sent in the same normal form the Worker's `local_ipc::normalize_command` produces (shell quoting
  dropped, git's global options folded away, `rm`'s flags canonicalised), so a re-spelled command is
  the same command to both sides.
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
