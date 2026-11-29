#!/usr/bin/env bash
# Full-suite command: Rust workspace tests, then TypeScript packages when a pnpm workspace exists.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo test --workspace
if command -v pnpm >/dev/null 2>&1 && [ -f pnpm-workspace.yaml ]; then
  pnpm -r --if-present run typecheck
  pnpm -r --if-present run test
fi
