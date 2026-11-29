# Generated contract artifacts (`schemas/`)

These files are **generated** from the Rust types in `crates/panel-protocol`. Do not edit them by
hand: the Rust crate is the single source of truth, so a hand edit is reverted by the next export
and caught by the drift gate.

* `schemas/json/<Type>.schema.json` — JSON Schema **Draft 2020-12** for every exported root type
  (wire envelopes, reconcile frames, `solution-mcp` tool contracts, loopback IPC, Stage 1-4
  domain payloads, and state enums). Each file carries its own `$defs`, so it validates
  standalone.
* `schemas/typescript/panel-protocol.d.ts` — the matching TypeScript declarations, including the
  discriminated unions (`{ type: "dispatch_explore"; data: ... }`) that
  `panel-web` and `pi-panel-bridge` exhaustively switch on.

## Regenerate

```bash
cargo run -p panel-protocol --bin export_schemas -- --write
```

## Verify (CI gate)

```bash
cargo run -p panel-protocol --bin export_schemas -- --check
```

`--check` exits `0` when the committed artifacts are byte-identical to what the Rust types render,
and non-zero when an artifact is `missing`, `modified`, or `stale` (the registry no longer produces
it). Output is deterministic, so a clean diff always means a real contract change — commit both the
Rust change and the regenerated artifacts in the same commit.

## Consumers

| Consumer | Artifact |
| :--- | :--- |
| `panel-web` | `schemas/typescript/panel-protocol.d.ts`, `schemas/json/AttentionCard.schema.json`, `AcceptanceBundle`, `ComparisonReport`, state enums |
| `pi-panel-bridge` | `schemas/typescript/panel-protocol.d.ts` (`LocalIpcRequest`/`LocalIpcResponse`, `ViolationEntry`), `schemas/json/IpcValidationErrorResponse.schema.json` |
| `panel-hub` / `panel-worker` | derive from the Rust crate directly; the schemas are the cross-language proof of the same contract |
| `solution-mcp` | `schemas/json/SubmitSolutionArgs.schema.json`, `GetSolutionStatusArgs`, `GetSolutionStatusResult`, `RefineSolutionArgs` |
