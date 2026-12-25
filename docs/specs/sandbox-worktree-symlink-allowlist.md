# Sandbox Worktree Symlink Allowlist Spec (`sandbox-worktree-symlink-allowlist`)

> **Status:** Ready for Implementation (`/grill-with-docs` Confirmed)
> **Baseline:** `main`
> **Related ADRs:** [ADR-0020](../adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md) · [ADR-0022](../adr/0022-acceptance-self-repair-and-landlock-managed-sandbox.md)
> **Related Docs:** [worker-config-guide.md](../worker-config-guide.md)

---

## 1. Problem Statement

`WorktreeManager::mount_gitignored_entries` (`crates/panel-worker/src/worktree_mgr.rs`, `ADR-0020`) automatically symlinks top-level gitignored entries from `<repo_root>` into each requirement's integration worktree (for example `<worktree>/runs -> <repo_root>/runs`, excluding `.git`, `.pi`, and `worktree_exclude_symlinks` which defaults to `["target"]`).

Meanwhile, `ManagedSandboxSpec::resolve_writable_paths` (`crates/panel-worker/src/sandbox.rs`, `ADR-0022`) enforces a Linux Landlock write-allowlist in which `<repo_root>`'s working tree is read-only and only the worktree root, `<repo_root>/.git`, `<repo_root>/.scratch/<brief_id>`, `/tmp`, toolchain caches, and `sandbox_writable_paths` are writable.

Because Linux Landlock evaluates path permissions on the **canonicalized symlink target**, every top-level gitignored directory mounted into a worktree via symlink (such as `runs/`, `runtime/`, shared datasets, or caches) resolves back to `<repo_root>/<entry>` and fails with `EACCES` during both Stage 2 (Grill) and Stage 3 (Implement / acceptance commands).

---

## 2. Confirmed Design Decisions

1. **Top-level worktree symlinks are writable**:
   - `<repo_root>`'s tracked working tree and all other external paths remain **read-only** unless explicitly allowlisted.
   - Any top-level symlink present in the active worktree (excluding `.git` and `.pi`) has its resolved target added to the Landlock write-allowlist.
2. **Unrestricted symlink target resolution (including secondary external symlinks)**:
   - If a gitignored entry in `<repo_root>` is itself a symlink pointing outside `<repo_root>` (e.g., an external shared dataset or run directory not committed to git), its canonicalized target is also allowlisted.
   - Dangling symlinks whose resolved target does not exist are skipped by `apply_landlock` (`if !path.exists() { continue; }`) without failing sandbox setup.
3. **Direct worktree scan (no extra `git` subprocess)**:
   - `ManagedSandboxSpec` accepts an optional `worktree_path: Option<PathBuf>`.
   - `ManagedSandboxSpec::resolve_writable_paths()` reads top-level entries of `worktree_path` directly (`fs::read_dir`), resolves relative symlink targets against `worktree_path`, and canonicalizes them into the writable set.
   - `worktree_exclude_symlinks` keeps its default `["target"]` so build directories remain isolated per worktree unless configured otherwise.
4. **Documentation sync**:
   - Update `docs/adr/0022-acceptance-self-repair-and-landlock-managed-sandbox.md` to clarify that `<repo_root>` tracked files remain read-only while top-level worktree symlinks (mounted per `ADR-0020`) are writable.
   - Update `docs/worker-config-guide.md` to document `worktree_exclude_symlinks` alongside `sandbox_writable_paths`.

---

## 3. Implementation Plan

1. **`crates/panel-worker/src/sandbox.rs`**:
   - Add `pub worktree_path: Option<PathBuf>` and `pub fn with_worktree_path(mut self, worktree_path: impl Into<PathBuf>) -> Self` to `ManagedSandboxSpec`.
   - In `ManagedSandboxSpec::resolve_writable_paths()`, when `self.worktree_path` is `Some(wt)` and exists, scan top-level entries of `wt` (`fs::read_dir`), skip `.git` and `.pi`, detect symlinks (`entry.file_type()?.is_symlink()`), resolve relative targets against `wt`, and call `insert_canonical(&mut paths, &resolved)` when the target exists.
2. **`crates/panel-worker/src/stage2_grill_runner.rs` & `crates/panel-worker/src/implement_flow_runner.rs`**:
   - Pass `.with_worktree_path(wt_path)` when constructing `ManagedSandboxSpec` for Stage 2 Grill sessions, Stage 3 Implement sessions, conflict-resolution sessions, and `run_verify_cmds` / acceptance commands.
3. **Docs**:
   - Update `docs/adr/0022-acceptance-self-repair-and-landlock-managed-sandbox.md`.
   - Update `docs/worker-config-guide.md`.

---

## 4. Verification Plan

- Unit tests in `crates/panel-worker/src/sandbox.rs`:
  - Worktree top-level symlink to `<repo_root>/<gitignored>` resolves and appears in `resolve_writable_paths()`.
  - Secondary symlink from `<repo_root>/<gitignored>` to an external directory outside `<repo_root>` resolves to the canonical external path.
  - Dangling symlinks and `.git`/`.pi` entries do not break `resolve_writable_paths()`.
- Run `cargo test -p panel-worker`.
