#!/usr/bin/env bash
# Full-suite command: the Rust workspace's lint bar and tests, then the TypeScript packages when a
# pnpm workspace exists.
#
# The lint bar is part of the gate, not a per-ticket memory exercise: every ticket's `verify_cmds`
# lists `cargo clippy … -D warnings`, and `panel-hub` also carries `#![deny(clippy::all)]` in-source,
# so a green suite that skipped clippy/fmt would evidence nothing about the branch's lint state.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
if command -v pnpm >/dev/null 2>&1 && [ -f pnpm-workspace.yaml ]; then
  pnpm -r --if-present run typecheck
  pnpm -r --if-present run test
  pnpm --filter panel-web build
fi
