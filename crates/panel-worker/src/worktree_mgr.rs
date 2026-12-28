//! Git worktree lifecycle: the WSL `/mnt/*` guard, Stage 2 read-only snapshots, and Stage 3
//! ticket worktrees.
//!
//! `GLOSSARY.md` §4 defines the **Read-Only Snapshot Worktree** (`Stage2ReadOnlyWorktree`) as a
//! detached, `chmod -R a-w` checkout at
//! `~/.panel/worktrees/<project_id>/<brief_id>-stage2-<kind>-r<round>`. It exists so Stage 2
//! exploration never races with the developer's own dirty working tree or with another concurrent
//! brief: the snapshot is cut from a committed `head_commit_sha`, so an uncommitted edit in the
//! main checkout cannot leak into (or be damaged by) an exploration round, and two concurrent
//! briefs never delete each other's snapshot.
//!
//! ```text
//! WorktreeManager::create_readonly_snapshot ─▶ git worktree add --detach ─▶ chmod -R a-w
//!                                            └▶ ReadOnlyWorktreeGuard ─▶ release()
//!                                                  chmod -R u+w ─▶ git worktree remove --force
//! ```
//!
//! # Why the teardown restores write bits first
//!
//! `chmod -R a-w` also drops the write bit on the directories, and deleting an entry requires
//! write permission on its parent directory. `git worktree remove --force` therefore fails with
//! `EACCES` on a tree that is still read-only, which is why [`ReadOnlyWorktreeGuard::release`]
//! runs `chmod -R u+w` first and only then asks Git to remove the worktree (see
//! `docs/specs/m4-panel-worker.md` "Further Notes").
//!
//! # The WSL `/mnt/[a-z]` guard
//!
//! On WSL a repository under `/mnt/c/…` lives on a Windows NTFS volume reached through the 9P
//! protocol. `git worktree` and concurrent `cargo`/`pnpm` builds on such a path are an order of
//! magnitude slower and deadlock on file locks, so [`detect_wsl_mnt_path`] turns that situation
//! into a structured [`WslMountWarning`] the daemon reports to the Commander instead of leaving it
//! as an unexplained slowdown.
//!
//! `panel-protocol` has no wire variant for a local environment warning yet, so the warning is a
//! structured value returned to the caller (it serializes to JSON for logging) rather than a
//! `WorkerEvent`; adding a Hub-visible event is a protocol change outside this ticket.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tokio::process::Command;

use crate::panel_home_dir;

/// The directory under `~/.panel` that holds every worktree the daemon manages.
pub const WORKTREES_DIR: &str = "worktrees";

/// The directory-name segment identifying a Stage 2 read-only snapshot,
/// formatted as `<brief_id>-stage2-<kind>-r<round>`.
pub const SNAPSHOT_DIR_PREFIX: &str = "stage2-";

/// The first path segment of every branch the daemon owns (`panel/<brief_id>/…`).
pub const PANEL_BRANCH_PREFIX: &str = "panel";

/// The branch suffix of a requirement's integration branch (`panel/<brief_id>/integration`).
pub const INTEGRATION_BRANCH_NAME: &str = "integration";

/// The machine-readable code carried by a [`WslMountWarning`].
pub const WSL_MNT_WARNING_CODE: &str = "wsl_mnt_9p_path";

/// The write bits `chmod -R a-w` clears, and `chmod -R u+w` restores the owner bit of.
const WRITE_BITS: u32 = 0o222;
const OWNER_WRITE_BIT: u32 = 0o200;

/// Outcome of a worktree cleanup pass (`ADR-0024`).
///
/// Any residual path (including `.stale-<unix_ms>` move-aside siblings) or branch that could not
/// be deleted is recorded explicitly rather than silently ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeCleanupOutcome {
    /// Residual filesystem paths paired with their underlying error reason.
    pub failed_paths: Vec<(PathBuf, String)>,
    /// Managed or subagent branch names paired with their underlying error reason.
    pub failed_branches: Vec<(String, String)>,
}

impl WorktreeCleanupOutcome {
    /// True when every target path, symlink, and branch was removed cleanly.
    pub fn is_clean(&self) -> bool {
        self.failed_paths.is_empty() && self.failed_branches.is_empty()
    }

    /// Merge another cleanup outcome into this one.
    pub fn merge(&mut self, other: Self) {
        self.failed_paths.extend(other.failed_paths);
        self.failed_branches.extend(other.failed_branches);
    }

    /// Produce a concise, human-readable summary of all failures.
    pub fn summary_reason(&self) -> String {
        let mut parts = Vec::new();
        for (path, err) in &self.failed_paths {
            parts.push(format!("{}: {err}", path.display()));
        }
        for (branch, err) in &self.failed_branches {
            parts.push(format!("branch `{branch}`: {err}"));
        }
        parts.join("; ")
    }
}

/// The path the kernel's build identification is read from, to tell WSL from plain Linux.
pub const PROC_VERSION_PATH: &str = "/proc/version";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a worktree operation could not be carried out.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    /// The process has no `HOME`, so `~/.panel/worktrees` cannot be resolved.
    #[error("no HOME: ~/.panel/worktrees cannot be resolved, so no worktree can be created")]
    HomeUnavailable,
    /// A value the worktree depends on is unusable, e.g. a project id that would escape the
    /// worktree root or a round of `0`.
    #[error("{field} {value:?} is not usable: {detail}")]
    InvalidArgument {
        /// Which argument was rejected, e.g. `head_commit_sha`.
        field: &'static str,
        /// The rejected value.
        value: String,
        /// Why it was rejected.
        detail: String,
    },
    /// Git does not know the requested commit.
    #[error("{commit} is not a commit in {repo_root}: {detail}")]
    UnknownCommit {
        /// The repository the commit was looked up in.
        repo_root: PathBuf,
        /// The requested commit-ish.
        commit: String,
        /// Git's own explanation.
        detail: String,
    },
    /// A `git` invocation failed.
    #[error("`{command}` failed{}: {stderr}", .status.map(|code| format!(" with exit code {code}")).unwrap_or_default())]
    Git {
        /// The command line, with the checkout already applied.
        command: String,
        /// The exit code, when the process exited.
        status: Option<i32>,
        /// Git's stderr, which is the only actionable part of the failure.
        stderr: String,
    },
    /// A filesystem operation failed.
    #[error("{path} could not be used: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

impl WorktreeError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

// ---------------------------------------------------------------------------
// The WSL `/mnt/[a-z]` guard
// ---------------------------------------------------------------------------

/// A structured warning that a repository sits on a Windows volume mounted under `/mnt/<drive>`.
///
/// Serializes to JSON so the daemon can log it verbatim; the `code` field is the stable,
/// machine-readable identifier and the message is for the Commander.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WslMountWarning {
    /// Stable warning code ([`WSL_MNT_WARNING_CODE`]).
    pub code: &'static str,
    /// The path that triggered the warning.
    pub repo_path: PathBuf,
    /// The mount root the path lives under, e.g. `/mnt/c`.
    pub mount_root: PathBuf,
    /// The single-letter Windows drive the mount root names.
    pub drive_letter: char,
    /// True when `/proc/version` identifies a WSL kernel, i.e. this really is the 9P path.
    pub wsl_kernel: bool,
    /// Human-readable description of the performance and locking risk.
    pub message: String,
    /// What the Commander should do about it.
    pub remediation: String,
}

impl WslMountWarning {
    /// The warning as one JSON line, which is the shape the daemon's log carries.
    ///
    /// `panel-protocol` has no `WorkerEvent` variant for a local environment warning, so the
    /// warning cannot travel to `panel-hub` yet; a JSON line is the emission this ticket can
    /// honestly provide, and the field names stay stable for whoever adds the wire variant.
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"code\":\"{WSL_MNT_WARNING_CODE}\",\"repo_path\":\"{}\"}}",
                self.repo_path.display()
            )
        })
    }
}

/// The `/mnt/<letter>` mount root `path` lives under, if any.
///
/// Matching is deliberately narrow: exactly one ASCII lowercase letter after `/mnt`, because that
/// is the only shape WSL-drive mounts take. `/mnt/wsl`, `/mnt/data`, and a `mnt/c` component below
/// the root are all *not* drive mounts and would be false positives.
pub fn wsl_mount_root(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    match components.next()? {
        Component::RootDir => {}
        _ => return None,
    }
    match components.next()? {
        Component::Normal(name) if name == "mnt" => {}
        _ => return None,
    }
    let drive = match components.next()? {
        Component::Normal(name) => name.to_str()?,
        _ => return None,
    };
    let mut chars = drive.chars();
    let letter = chars.next()?;
    if chars.next().is_some() || !letter.is_ascii_lowercase() {
        return None;
    }
    Some(Path::new("/mnt").join(letter.to_string()))
}

/// True when `path` is on a `/mnt/<drive-letter>` mount.
pub fn is_wsl_mnt_path(path: &Path) -> bool {
    wsl_mount_root(path).is_some()
}

/// True when a `/proc/version` line identifies a WSL kernel.
///
/// Both WSL 1 (`Microsoft`) and WSL 2 (`microsoft-standard-WSL2`) spell the marker this way, with
/// the case depending on the build, so the comparison is case-insensitive.
pub fn is_wsl_kernel(proc_version: &str) -> bool {
    let lowered = proc_version.to_ascii_lowercase();
    lowered.contains("microsoft") || lowered.contains("wsl")
}

/// Detect the WSL 9P mount risk for `repo_root`, returning the structured warning when it applies.
///
/// The path shape alone decides *whether* the warning applies — a `/mnt/c` path is a Windows
/// volume whether or not `/proc/version` was readable — while the kernel probe only enriches it
/// (`wsl_kernel`), so the guard still fires in a container that hides `/proc/version`.
pub fn detect_wsl_mnt_path(repo_root: &Path) -> Option<WslMountWarning> {
    // The module spec checks the *canonical* repository path: a bound path of `.` or
    // `../repo/../repo` must still be recognised as living on `/mnt/c`.
    let repo_root = canonical_repo_path(repo_root);
    let mount_root = wsl_mount_root(&repo_root)?;
    let drive_letter = mount_root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.chars().next())
        .expect("a detected mount root always ends in one drive letter");
    let wsl_kernel = read_proc_version().is_some_and(|version| is_wsl_kernel(&version));

    Some(WslMountWarning {
        code: WSL_MNT_WARNING_CODE,
        repo_path: repo_root.clone(),
        mount_root: mount_root.clone(),
        drive_letter,
        wsl_kernel,
        message: format!(
            "repository {} is on {}, a Windows NTFS volume mounted through the 9P protocol: \
             git worktree operations and concurrent cargo/pnpm builds are roughly 10x slower \
             there and file locks deadlock when several worktrees build at once",
            repo_root.display(),
            mount_root.display()
        ),
        remediation: format!(
            "move the bound repository onto the WSL ext4 filesystem (for example ~/src/…) and \
             re-bind it; do not keep a {} checkout as the working copy",
            mount_root.display()
        ),
    })
}

fn read_proc_version() -> Option<String> {
    std::fs::read_to_string(PROC_VERSION_PATH).ok()
}

/// `path` as an absolute, `.`/`..`-free path: `canonicalize` when the path exists, a lexical fold
/// against the current directory otherwise.
///
/// The guard must answer for a repository that has not been created yet as well as for one that
/// has, and `canonicalize` refuses the former, so the lexical fallback keeps the answer stable
/// instead of silently dropping the warning.
fn canonical_repo_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut folded = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other.as_os_str()),
        }
    }
    folded
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

/// Apply `chmod -R <transform>` to `root`, never following a symlink out of the tree.
///
/// A tracker may commit a symlink that points anywhere — at the developer's own checkout, at
/// `/etc`, or at a path that does not exist. Symlinks are therefore *skipped entirely*: their
/// target is never chmod'ed (which would mutate the main working tree during a Stage 2 round) and
/// a dangling one cannot fail the walk, because nothing is resolved. `chmod -R` itself also leaves
/// symlinks alone, so this matches the command the spec names.
fn set_tree_mode(root: &Path, transform: fn(u32) -> u32) -> Result<(), WorktreeError> {
    let metadata =
        std::fs::symlink_metadata(root).map_err(|source| WorktreeError::io(root, source))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Ok(());
    }
    let mode = metadata.permissions().mode();
    let transformed = transform(mode);
    if transformed != mode {
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(transformed))
            .map_err(|source| WorktreeError::io(root, source))?;
    }
    if !file_type.is_dir() {
        return Ok(());
    }
    let entries = std::fs::read_dir(root).map_err(|source| WorktreeError::io(root, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| WorktreeError::io(root, source))?;
        set_tree_mode(&entry.path(), transform)?;
    }
    Ok(())
}

fn clear_write_bits(mode: u32) -> u32 {
    mode & !WRITE_BITS
}

fn restore_owner_write_bit(mode: u32) -> u32 {
    mode | OWNER_WRITE_BIT
}

/// `chmod -R a-w`.
pub fn make_tree_read_only(root: &Path) -> Result<(), WorktreeError> {
    set_tree_mode(root, clear_write_bits)
}

/// `chmod -R u+w`.
pub fn restore_tree_write_permissions(root: &Path) -> Result<(), WorktreeError> {
    set_tree_mode(root, restore_owner_write_bit)
}

/// Fault-tolerant recursive `chmod -R u+w` that never follows symlinks and never aborts the walk
/// on a single `EPERM`/`EACCES` entry (`ADR-0024`). Returns `(path, error)` pairs for any entries
/// whose permissions could not be updated or whose directory could not be read.
pub fn restore_tree_write_permissions_tolerant(root: &Path) -> Vec<(PathBuf, String)> {
    let mut errors = Vec::new();
    restore_tree_write_permissions_tolerant_inner(root, &mut errors);
    errors
}

fn restore_tree_write_permissions_tolerant_inner(root: &Path, errors: &mut Vec<(PathBuf, String)>) {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                errors.push((root.to_path_buf(), err.to_string()));
            }
            return;
        }
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return;
    }
    let mode = metadata.permissions().mode();
    let transformed = restore_owner_write_bit(mode);
    if transformed != mode {
        if let Err(err) =
            std::fs::set_permissions(root, std::fs::Permissions::from_mode(transformed))
        {
            errors.push((root.to_path_buf(), err.to_string()));
        }
    }
    if !file_type.is_dir() {
        return;
    }
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(err) => {
            errors.push((root.to_path_buf(), err.to_string()));
            return;
        }
    };
    for entry in entries {
        match entry {
            Ok(entry) => restore_tree_write_permissions_tolerant_inner(&entry.path(), errors),
            Err(err) => errors.push((root.to_path_buf(), err.to_string())),
        }
    }
}

/// True when `path` exists on disk or is a (possibly dangling) symlink.
fn path_exists_or_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// True when `path`'s final filename already carries a `.stale-` suffix.
pub fn is_stale_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains(".stale-"))
}

/// On Unix, returns the first `(current_euid, entry_uid, entry_path)` encountered under `root`
/// (without following symlinks) whose owner UID differs from the current process effective UID.
#[cfg(unix)]
pub fn first_owner_uid_mismatch(root: &Path) -> Option<(u32, u32, PathBuf)> {
    use std::os::unix::fs::MetadataExt;
    let current_uid = std::fs::metadata("/proc/self").ok()?.uid();
    first_owner_uid_mismatch_against(root, current_uid)
}

#[cfg(unix)]
fn first_owner_uid_mismatch_against(root: &Path, expected_uid: u32) -> Option<(u32, u32, PathBuf)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(root).ok()?;
    let entry_uid = metadata.uid();
    if entry_uid != expected_uid {
        return Some((expected_uid, entry_uid, root.to_path_buf()));
    }
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return None;
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        if let Some(found) = first_owner_uid_mismatch_against(&entry.path(), expected_uid) {
            return Some(found);
        }
    }
    None
}

/// Remove `dir` if it exists and is completely empty.
fn remove_dir_if_empty(dir: &Path) {
    if dir.is_dir() && std::fs::read_dir(dir).is_ok_and(|mut it| it.next().is_none()) {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Compute a move-aside sibling name `<path>.stale-<unix_ms>`.
pub fn stale_sibling_path(path: &Path) -> PathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".stale-{millis}"));
    path.with_file_name(name)
}

/// Unified forced worktree removal pipeline (`ADR-0024`).
///
/// Steps:
/// 1. If `path` is a symlink, unlink it directly without touching its target.
/// 2. `git worktree unlock <path>` (ignoring unlocked errors).
/// 3. `git worktree remove --force --force <path>` (covers locked worktrees and submodules).
/// 4. If `path` still exists, run fault-tolerant recursive `chmod u+w`, `remove_dir_all`, and
///    `git worktree prune`.
/// 5. If `path` still cannot be removed, move it aside to `<path>.stale-<unix_ms>` and run
///    `git worktree prune` — STILL returning `Err((stale_or_orig_path, reason))` so callers never
///    hide unreleased disk usage.
pub async fn force_remove_git_worktree(
    repo_root: &Path,
    git_program: &Path,
    path: &Path,
) -> Result<(), (PathBuf, String)> {
    // 1. Direct symlink unlink.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return std::fs::remove_file(path)
                .map_err(|err| (path.to_path_buf(), format!("unlink symlink failed: {err}")));
        }
    }

    let path_str = path.to_str();
    let mut git_err_msg = None;

    if let Some(p_str) = path_str {
        // 2. Unlock if locked (ignore error if not locked or unregistered).
        let _ = git(repo_root, git_program, &["worktree", "unlock", p_str]).await;

        // 3. Double `--force` removes locked worktrees and submodules.
        match git(
            repo_root,
            git_program,
            &["worktree", "remove", "--force", "--force", p_str],
        )
        .await
        {
            Ok(_) if !path_exists_or_symlink(path) => return Ok(()),
            Ok(_) => {}
            Err(err) => {
                git_err_msg = Some(err.to_string());
            }
        }
    }

    if !path_exists_or_symlink(path) {
        let _ = git(repo_root, git_program, &["worktree", "prune"]).await;
        return Ok(());
    }

    // 4. Fault-tolerant recursive `chmod u+w` + `remove_dir_all` + `git worktree prune`.
    let restore_path = path.to_path_buf();
    let chmod_errors =
        tokio::task::spawn_blocking(move || restore_tree_write_permissions_tolerant(&restore_path))
            .await
            .unwrap_or_else(|err| vec![(path.to_path_buf(), err.to_string())]);

    let remove_result = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };

    let _ = git(repo_root, git_program, &["worktree", "prune"]).await;

    if remove_result.is_ok() || !path_exists_or_symlink(path) {
        return Ok(());
    }

    let remove_err = remove_result
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    let mut reason_parts = Vec::new();
    if let Some(ge) = git_err_msg {
        reason_parts.push(ge);
    }
    if !remove_err.is_empty() {
        reason_parts.push(format!("remove failed: {remove_err}"));
    }
    if !chmod_errors.is_empty() {
        reason_parts.push(format!("chmod errors: {}", chmod_errors.len()));
    }
    let mut has_uid_mismatch = false;
    #[cfg(unix)]
    if let Some((current_uid, entry_uid, entry_path)) = first_owner_uid_mismatch(path) {
        has_uid_mismatch = true;
        reason_parts.push(format!(
            "owner uid mismatch (current uid={current_uid}, found uid={entry_uid} at {}); delete manually as owner/root",
            entry_path.display()
        ));
    }
    let base_reason = reason_parts.join("; ");
    let base_reason = if !has_uid_mismatch
        && base_reason
            .to_ascii_lowercase()
            .contains("permission denied")
    {
        format!("{base_reason}; delete manually at {}", path.display())
    } else {
        base_reason
    };

    // 5. Move-aside `<path>.stale-<unix_ms>` so the original path is free for rebuild,
    //    while STILL reporting the `.stale-*` path as a cleanup failure.
    //    Never stack another `.stale-*` suffix onto an already-stale path.
    if is_stale_path(path) {
        let reason = if base_reason.contains(&path.display().to_string()) {
            base_reason
        } else {
            format!("{base_reason} (at {})", path.display())
        };
        return Err((path.to_path_buf(), reason));
    }
    let stale = stale_sibling_path(path);
    match std::fs::rename(path, &stale) {
        Ok(()) => {
            let _ = git(repo_root, git_program, &["worktree", "prune"]).await;
            Err((
                stale,
                format!("moved unremovable directory aside ({base_reason})"),
            ))
        }
        Err(rename_err) => Err((
            path.to_path_buf(),
            format!("{base_reason}; move-aside rename failed: {rename_err}"),
        )),
    }
}

/// Recursively copies `src` into `dst`, skipping symlinks so host paths outside the tree are
/// never followed or materialized inside a Stage 2 read-only snapshot (`ADR-0016`).
pub fn copy_dir_skip_symlinks(src: &Path, dst: &Path) -> Result<(), WorktreeError> {
    let meta = std::fs::symlink_metadata(src).map_err(|source| WorktreeError::io(src, source))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dst).map_err(|source| WorktreeError::io(dst, source))?;
    let entries = std::fs::read_dir(src).map_err(|source| WorktreeError::io(src, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| WorktreeError::io(src, source))?;
        let src_path = entry.path();
        let entry_meta = std::fs::symlink_metadata(&src_path)
            .map_err(|source| WorktreeError::io(&src_path, source))?;
        let ft = entry_meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_skip_symlinks(&src_path, &dst_path)?;
        } else if ft.is_file() {
            std::fs::copy(&src_path, &dst_path)
                .map_err(|source| WorktreeError::io(&dst_path, source))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// Reject an identifier that could escape its directory or produce an ambiguous branch name.
fn validate_identifier(field: &'static str, value: &str) -> Result<(), WorktreeError> {
    let usable = !value.is_empty()
        && !value.starts_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if usable {
        Ok(())
    } else {
        Err(WorktreeError::InvalidArgument {
            field,
            value: value.to_string(),
            detail: "use 1+ of [A-Za-z0-9._-], and do not start with '.', so the identifier \
                     cannot escape the worktree directory or produce an ambiguous branch name"
                .to_string(),
        })
    }
}

// ---------------------------------------------------------------------------
// Git plumbing
// ---------------------------------------------------------------------------

/// Run `git -C <repo_root> <args>` and return trimmed stdout.
async fn git(repo_root: &Path, git_program: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let output = Command::new(git_program)
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|source| WorktreeError::io(git_program, source))?;
    if !output.status.success() {
        return Err(WorktreeError::Git {
            command: format!("git {}", args.join(" ")),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn path_arg(path: &Path) -> Result<&str, WorktreeError> {
    path.to_str().ok_or_else(|| WorktreeError::InvalidArgument {
        field: "path",
        value: path.to_string_lossy().into_owned(),
        detail: "the path is not valid UTF-8, so it cannot be passed as a git argument".to_string(),
    })
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// Owns where worktrees live and how they are created and destroyed.
///
/// `repo_root` is the bound repository's working-tree root: every Git command runs there, and the
/// worktrees themselves live *outside* it, under `~/.panel/worktrees`, so a snapshot never shows up
/// as an untracked directory in the developer's own checkout.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    worktrees_dir: PathBuf,
    home_dir: Option<PathBuf>,
    git_program: PathBuf,
    exclude_symlinks: Vec<String>,
    /// Per-snapshot-path generation counter so an async `Drop` cleanup from an earlier
    /// `ReadOnlyWorktreeGuard` can never delete a freshly created snapshot at the same path.
    snapshot_generations: Arc<Mutex<HashMap<PathBuf, u64>>>,
    /// Per-snapshot-path async mutex serialising creation, explicit release, and background drop.
    snapshot_locks: Arc<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>,
}

impl WorktreeManager {
    /// A manager for `repo_root` whose worktrees live at `~/.panel/worktrees`.
    pub fn new(repo_root: impl Into<PathBuf>) -> Result<Self, WorktreeError> {
        Self::from_panel_home(panel_home_dir(), repo_root)
    }

    /// [`Self::new`] against an explicit panel directory, so the `HOME`-less branch is testable.
    pub fn from_panel_home(
        panel_home: Option<PathBuf>,
        repo_root: impl Into<PathBuf>,
    ) -> Result<Self, WorktreeError> {
        let panel_home = panel_home.ok_or(WorktreeError::HomeUnavailable)?;
        Ok(
            Self::with_worktrees_dir(repo_root, panel_home.join(WORKTREES_DIR))
                .with_home_dir(std::env::var_os("HOME").map(PathBuf::from)),
        )
    }

    /// A manager with an explicit worktree root, which is how tests keep `$HOME` untouched.
    pub fn with_worktrees_dir(
        repo_root: impl Into<PathBuf>,
        worktrees_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            repo_root: repo_root.into(),
            worktrees_dir: worktrees_dir.into(),
            home_dir: None,
            // `git` is resolved through `PATH` on purpose: unlike the agent binary, Git is a
            // host-level tool the daemon does not ship or pin.
            git_program: PathBuf::from("git"),
            exclude_symlinks: vec!["target".to_string()],
            snapshot_generations: Arc::new(Mutex::new(HashMap::new())),
            snapshot_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Override the user home directory used for `$HOME/worktrees/<brief_id>-integration` managed
    /// symlinks (so tests never pollute the real `$HOME`).
    pub fn with_home_dir(mut self, home_dir: Option<PathBuf>) -> Self {
        self.home_dir = home_dir;
        self
    }

    /// The configured home directory for managed subagent symlinks, if any.
    pub fn home_dir(&self) -> Option<&Path> {
        self.home_dir.as_deref()
    }

    /// Override top-level gitignored entry names excluded from worktree symlink mounting.
    pub fn with_exclude_symlinks(mut self, exclude_symlinks: Vec<String>) -> Self {
        self.exclude_symlinks = exclude_symlinks;
        self
    }

    /// The `git` executable path.
    pub fn git_program(&self) -> &Path {
        &self.git_program
    }

    /// Override the `git` executable, for hosts that keep it outside `PATH`.
    pub fn with_git_program(mut self, git_program: impl Into<PathBuf>) -> Self {
        self.git_program = git_program.into();
        self
    }

    /// The bound repository every worktree is cut from.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// The directory every managed worktree lives under.
    pub fn worktrees_dir(&self) -> &Path {
        &self.worktrees_dir
    }

    /// `~/.panel/worktrees/<project_id>/<brief_id>-stage2-<kind>-r<round>`.
    ///
    /// Includes both `brief_id` and `kind` (`explore` or `compare`) so concurrent briefs on the
    /// same project — and back-to-back Stage 2.1/2.3 rounds — never collide on or delete each
    /// other's read-only snapshot worktree.
    pub fn snapshot_path(
        &self,
        project_id: &str,
        brief_id: &str,
        kind: &str,
        round: u32,
    ) -> Result<PathBuf, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_identifier("brief_id", brief_id)?;
        validate_identifier("kind", kind)?;
        validate_round(round)?;
        Ok(self
            .worktrees_dir
            .join(project_id)
            .join(format!("{brief_id}-{SNAPSHOT_DIR_PREFIX}{kind}-r{round}")))
    }

    fn snapshot_lock(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .snapshot_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(path.to_path_buf())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn bump_snapshot_generation(&self, path: &Path) -> u64 {
        let mut generations = self
            .snapshot_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = generations.entry(path.to_path_buf()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    fn snapshot_generation(&self, path: &Path) -> u64 {
        self.snapshot_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    /// `panel/<brief_id>/integration`.
    pub fn integration_branch(&self, brief_id: &str) -> Result<String, WorktreeError> {
        validate_identifier("brief_id", brief_id)?;
        Ok(format!(
            "{PANEL_BRANCH_PREFIX}/{brief_id}/{INTEGRATION_BRANCH_NAME}"
        ))
    }

    /// `panel/<brief_id>/<ticket_id>`.
    pub fn ticket_branch(&self, brief_id: &str, ticket_id: &str) -> Result<String, WorktreeError> {
        validate_identifier("brief_id", brief_id)?;
        validate_identifier("ticket_id", ticket_id)?;
        Ok(format!("{PANEL_BRANCH_PREFIX}/{brief_id}/{ticket_id}"))
    }

    /// `<worktrees_dir>/<project_id>/<brief_id>-<ticket_id>`.
    ///
    /// This is the layout `docs/specs/m4-panel-worker.md` §"Submodule Responsibilities" and the
    /// Stage 3 ticket AC name (`~/.panel/worktrees/<project_id>/<brief_id>-<ticket_id>`), so a
    /// `verify_loop` written against that contract finds the ticket worktree where it expects it.
    pub fn ticket_worktree_path(
        &self,
        project_id: &str,
        brief_id: &str,
        ticket_id: &str,
    ) -> Result<PathBuf, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_identifier("brief_id", brief_id)?;
        validate_identifier("ticket_id", ticket_id)?;
        Ok(self
            .worktrees_dir
            .join(project_id)
            .join(format!("{brief_id}-{ticket_id}")))
    }

    /// The WSL `/mnt/[a-z]` performance/locking warning for the bound repository, if it applies.
    pub fn wsl_warning(&self) -> Option<WslMountWarning> {
        detect_wsl_mnt_path(&self.repo_root)
    }

    /// The WSL `/mnt/[a-z]` performance/locking warning for `worktrees_dir`, if it applies (`ADR-0016`).
    pub fn worktrees_wsl_warning(&self) -> Option<WslMountWarning> {
        detect_wsl_mnt_path(&self.worktrees_dir)
    }

    /// Report the WSL warning for the bound repository and `worktrees_dir` on stderr as JSON lines.
    pub fn report_wsl_warning(&self) -> Option<WslMountWarning> {
        let repo_warning = self.wsl_warning();
        if let Some(warning) = &repo_warning {
            eprintln!("{}", warning.to_json_line());
        }
        let wt_warning = self.worktrees_wsl_warning();
        if let Some(warning) = &wt_warning {
            eprintln!("{}", warning.to_json_line());
        }
        repo_warning.or(wt_warning)
    }

    /// `<worktrees_dir>/<project_id>/<brief_id>-integration`.
    pub fn integration_worktree_path(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> Result<PathBuf, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_identifier("brief_id", brief_id)?;
        Ok(self
            .worktrees_dir
            .join(project_id)
            .join(format!("{brief_id}-integration")))
    }

    /// `<worktrees_dir>/<project_id>/worktrees/<brief_id>-integration` (`ADR-0024` Addendum).
    ///
    /// Primary `Subagent Worktree Container` layout produced natively by `pi-subagents` inside
    /// `Worktrees Root` (`{dirname(repoRoot)}/worktrees/{basename(repoRoot)}/pi-worktree-*`).
    pub fn nested_subagent_container_path(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> Result<PathBuf, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_identifier("brief_id", brief_id)?;
        Ok(self
            .worktrees_dir
            .join(project_id)
            .join(WORKTREES_DIR)
            .join(format!("{brief_id}-integration")))
    }

    /// `<worktrees_dir>/<project_id>/<brief_id>-subagents` (`ADR-0024`).
    ///
    /// Physical backing directory for `pi-subagents` child worktrees so `pwd -P` stays inside
    /// `<worktrees_dir>/<project_id>/` and triggers the managed `post-checkout` symlink hook.
    pub fn subagent_container_path(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> Result<PathBuf, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_identifier("brief_id", brief_id)?;
        Ok(self
            .worktrees_dir
            .join(project_id)
            .join(format!("{brief_id}-subagents")))
    }

    /// `<home_dir>/worktrees/<brief_id>-integration` managed symlink path (`ADR-0024`).
    pub fn managed_subagent_symlink_path(
        &self,
        brief_id: &str,
    ) -> Result<Option<PathBuf>, WorktreeError> {
        validate_identifier("brief_id", brief_id)?;
        Ok(self
            .home_dir
            .as_ref()
            .map(|h| h.join("worktrees").join(format!("{brief_id}-integration"))))
    }

    /// Idempotently creates `<worktrees_dir>/<project_id>/<brief_id>-subagents` and maintains
    /// the managed symlink `$HOME/worktrees/<brief_id>-integration -> <container>`.
    ///
    /// If `$HOME/worktrees/<brief_id>-integration` is a legacy plain directory, non-colliding
    /// entries inside it are moved into `<container>` before replacing it with a symlink.
    pub fn ensure_subagent_container(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> Result<PathBuf, WorktreeError> {
        let container = self.subagent_container_path(project_id, brief_id)?;
        std::fs::create_dir_all(&container)
            .map_err(|source| WorktreeError::io(&container, source))?;
        let canonical_container = container
            .canonicalize()
            .unwrap_or_else(|_| container.clone());

        #[cfg(unix)]
        if let Some(symlink_path) = self.managed_subagent_symlink_path(brief_id)? {
            if let Some(parent) = symlink_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|source| WorktreeError::io(parent, source))?;
            }
            match std::fs::symlink_metadata(&symlink_path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let existing_target = std::fs::read_link(&symlink_path).ok();
                    let matches = existing_target.as_deref() == Some(canonical_container.as_path())
                        || existing_target.as_deref() == Some(container.as_path());
                    if !matches {
                        std::fs::remove_file(&symlink_path)
                            .map_err(|source| WorktreeError::io(&symlink_path, source))?;
                        std::os::unix::fs::symlink(&canonical_container, &symlink_path)
                            .map_err(|source| WorktreeError::io(&symlink_path, source))?;
                    }
                }
                Ok(meta) if meta.file_type().is_dir() => {
                    // Legacy plain directory: migrate non-colliding entries into container before
                    // replacing with a symlink.
                    let mut can_replace = true;
                    if let Ok(entries) = std::fs::read_dir(&symlink_path) {
                        for entry in entries.flatten() {
                            let dest = container.join(entry.file_name());
                            if path_exists_or_symlink(&dest) {
                                can_replace = false;
                                continue;
                            }
                            if std::fs::rename(entry.path(), &dest).is_err() {
                                can_replace = false;
                            }
                        }
                    }
                    if can_replace && std::fs::remove_dir(&symlink_path).is_ok() {
                        std::os::unix::fs::symlink(&canonical_container, &symlink_path)
                            .map_err(|source| WorktreeError::io(&symlink_path, source))?;
                    }
                }
                Ok(_) => {
                    // Unexpected regular file at symlink path; leave untouched.
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    std::os::unix::fs::symlink(&canonical_container, &symlink_path)
                        .map_err(|source| WorktreeError::io(&symlink_path, source))?;
                }
                Err(err) => return Err(WorktreeError::io(&symlink_path, err)),
            }
        }

        Ok(container)
    }

    /// Creates or reattaches `<worktrees_dir>/<project_id>/<brief_id>-integration` on
    /// `panel/<brief_id>/integration` without running `git checkout` in `repo_root` (`ADR-0016`).
    ///
    /// Also evicts any foreign worktree holding `refs/heads/panel/<brief_id>/integration` at a
    /// different path, and ensures the managed `<brief_id>-subagents` container and symlink exist.
    pub async fn ensure_integration_worktree(
        &self,
        project_id: &str,
        brief_id: &str,
        target_branch: &str,
        base_sha: Option<&str>,
    ) -> Result<PathBuf, WorktreeError> {
        if target_branch.trim().is_empty() {
            return Err(WorktreeError::InvalidArgument {
                field: "target_branch",
                value: target_branch.to_string(),
                detail: "target_branch must not be empty".to_string(),
            });
        }
        let branch = self.integration_branch(brief_id)?;
        let branch_ref = format!("refs/heads/{branch}");
        let wt_path = self.integration_worktree_path(project_id, brief_id)?;
        let canonical_target = wt_path.canonicalize().unwrap_or_else(|_| wt_path.clone());

        let resolved_base = match base_sha.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sha) => {
                self.resolve_commit(sha).await?;
                sha.to_string()
            }
            None => {
                let target_ref = format!("refs/heads/{}", target_branch.trim());
                if self.branch_exists(&target_ref).await? {
                    git(
                        &self.repo_root,
                        &self.git_program,
                        &["rev-parse", "--verify", &target_ref],
                    )
                    .await?
                } else {
                    git(
                        &self.repo_root,
                        &self.git_program,
                        &["rev-parse", "--verify", "HEAD"],
                    )
                    .await?
                }
            }
        };
        self.ensure_integration_branch(brief_id, &resolved_base)
            .await?;
        self.install_post_checkout_hook(project_id).await?;

        // Evict any foreign worktree currently holding `refs/heads/panel/<brief_id>/integration`.
        let canonical_repo = self
            .repo_root
            .canonicalize()
            .unwrap_or_else(|_| self.repo_root.clone());
        if let Ok(porcelain) = git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "list", "--porcelain"],
        )
        .await
        {
            for (other_path, other_branch) in parse_porcelain_worktrees(&porcelain) {
                if other_branch.as_deref() != Some(branch_ref.as_str()) {
                    continue;
                }
                let other_canon = other_path
                    .canonicalize()
                    .unwrap_or_else(|_| other_path.clone());
                if other_canon == canonical_repo || other_canon == canonical_target {
                    continue;
                }
                if let Err((failed_path, err)) =
                    force_remove_git_worktree(&self.repo_root, &self.git_program, &other_path).await
                {
                    return Err(WorktreeError::io(
                        failed_path,
                        std::io::Error::other(format!(
                            "could not evict foreign worktree holding {branch}: {err}"
                        )),
                    ));
                }
            }
        }

        if wt_path.join(".git").exists() {
            if let Ok(checked_out) = git(
                &wt_path,
                &self.git_program,
                &["symbolic-ref", "-q", "--short", "HEAD"],
            )
            .await
            {
                if checked_out.trim() == branch {
                    self.mount_gitignored_entries(&wt_path).await?;
                    return Ok(wt_path);
                }
            }
        }

        self.prepare_worktree_dir(&wt_path).await?;
        let path_str = path_arg(&wt_path)?;
        git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "add", path_str, &branch],
        )
        .await?;
        self.mount_gitignored_entries(&wt_path).await?;
        Ok(wt_path)
    }

    /// Idempotently mounts top-level gitignored entries from `repo_root` into `worktree_path`
    /// via symlinks, and registers `/<entry>` + `/<entry>/` in the worktree's Git exclude file so
    /// `git status --porcelain` stays clean (`ADR-0020` D-S2-1).
    pub async fn mount_gitignored_entries(
        &self,
        worktree_path: &Path,
    ) -> Result<(), WorktreeError> {
        let scratch_dir = self.repo_root.join(".scratch");
        std::fs::create_dir_all(&scratch_dir)
            .map_err(|source| WorktreeError::io(&scratch_dir, source))?;

        let mut candidates = Vec::new();
        let entries = std::fs::read_dir(&self.repo_root)
            .map_err(|source| WorktreeError::io(&self.repo_root, source))?;
        for entry in entries {
            let entry = entry.map_err(|source| WorktreeError::io(&self.repo_root, source))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name == ".git" || name == ".pi" || self.exclude_symlinks.iter().any(|ex| ex == &name)
            {
                continue;
            }
            candidates.push(name);
        }
        candidates.sort();
        if candidates.is_empty() {
            return Ok(());
        }

        let mut stdin_bytes = Vec::new();
        for name in &candidates {
            stdin_bytes.extend_from_slice(name.as_bytes());
            stdin_bytes.push(0);
        }

        let mut child = Command::new(&self.git_program)
            .arg("-C")
            .arg(&self.repo_root)
            .args(["check-ignore", "--stdin", "-z"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| WorktreeError::io(&self.git_program, source))?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin
                .write_all(&stdin_bytes)
                .await
                .map_err(|source| WorktreeError::io(&self.git_program, source))?;
        }
        let output = child
            .wait_with_output()
            .await
            .map_err(|source| WorktreeError::io(&self.git_program, source))?;
        // exit code 0: some paths ignored; exit code 1: no paths ignored.
        if !matches!(output.status.code(), Some(0 | 1)) {
            return Err(WorktreeError::Git {
                command: "git check-ignore --stdin -z".to_string(),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        let ignored: Vec<String> = output
            .stdout
            .split(|b| *b == 0)
            .filter(|slice| !slice.is_empty())
            .filter_map(|slice| std::str::from_utf8(slice).ok())
            .map(str::to_owned)
            .collect();
        if ignored.is_empty() {
            return Ok(());
        }

        let canonical_repo = self
            .repo_root
            .canonicalize()
            .unwrap_or_else(|_| self.repo_root.clone());

        for name in &ignored {
            let target = canonical_repo.join(name);
            let link_path = worktree_path.join(name);
            match std::fs::symlink_metadata(&link_path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    if std::fs::read_link(&link_path).ok().as_deref() == Some(target.as_path()) {
                        continue;
                    }
                    std::fs::remove_file(&link_path)
                        .map_err(|source| WorktreeError::io(&link_path, source))?;
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&target, &link_path)
                        .map_err(|source| WorktreeError::io(&link_path, source))?;
                }
                Ok(_) => {
                    // Existing tracked/real file or directory; do not clobber.
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&target, &link_path)
                        .map_err(|source| WorktreeError::io(&link_path, source))?;
                }
                Err(err) => return Err(WorktreeError::io(&link_path, err)),
            }
        }

        // Register /<entry> and /<entry>/ in the worktree's Git exclude file so directory-slash
        // rules in .gitignore don't treat symlinks as untracked files.
        let exclude_rel = git(
            worktree_path,
            &self.git_program,
            &["rev-parse", "--git-path", "info/exclude"],
        )
        .await?;
        let exclude_path = if Path::new(&exclude_rel).is_absolute() {
            PathBuf::from(&exclude_rel)
        } else {
            worktree_path.join(&exclude_rel)
        };
        if let Some(parent) = exclude_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| WorktreeError::io(parent, source))?;
        }
        let existing = std::fs::read_to_string(&exclude_path).unwrap_or_default();
        let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
        let mut changed = false;
        for name in &ignored {
            for pattern in [format!("/{name}"), format!("/{name}/")] {
                if !lines.iter().any(|l| l == &pattern) {
                    lines.push(pattern);
                    changed = true;
                }
            }
        }
        if changed {
            let mut content = lines.join("\n");
            content.push('\n');
            std::fs::write(&exclude_path, content)
                .map_err(|source| WorktreeError::io(&exclude_path, source))?;
        }

        Ok(())
    }

    /// Installs an idempotent `post-checkout` hook in `repo_root` that chains any pre-existing
    /// user hook and automatically mounts gitignored symlinks into any child worktree created
    /// under `<worktrees_dir>/<project_id>/` (`ADR-0020` D-S2-1).
    pub async fn install_post_checkout_hook(&self, project_id: &str) -> Result<(), WorktreeError> {
        validate_identifier("project_id", project_id)?;
        let hooks_rel = git(
            &self.repo_root,
            &self.git_program,
            &["rev-parse", "--git-path", "hooks"],
        )
        .await?;
        let hooks_dir = if Path::new(&hooks_rel).is_absolute() {
            PathBuf::from(&hooks_rel)
        } else {
            self.repo_root.join(&hooks_rel)
        };
        std::fs::create_dir_all(&hooks_dir)
            .map_err(|source| WorktreeError::io(&hooks_dir, source))?;

        let hook_path = hooks_dir.join("post-checkout");
        let orig_path = hooks_dir.join("post-checkout.panel-orig");
        const MARKER: &str = "# panel-worker-managed-post-checkout";

        if hook_path.exists() {
            let current = std::fs::read_to_string(&hook_path).unwrap_or_default();
            if !current.contains(MARKER) && !orig_path.exists() {
                std::fs::rename(&hook_path, &orig_path)
                    .map_err(|source| WorktreeError::io(&hook_path, source))?;
            }
        }

        let canonical_repo = self
            .repo_root
            .canonicalize()
            .unwrap_or_else(|_| self.repo_root.clone());
        let project_wt_dir = self.worktrees_dir.join(project_id);
        let canonical_project_wt = project_wt_dir
            .canonicalize()
            .unwrap_or_else(|_| project_wt_dir.clone());
        let excludes = self.exclude_symlinks.join("|");

        let script = format!(
            "#!/bin/sh\n\
             {MARKER}\n\
             HOOK_DIR=\"$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd -P)\"\n\
             if [ -x \"$HOOK_DIR/post-checkout.panel-orig\" ]; then\n\
               \"$HOOK_DIR/post-checkout.panel-orig\" \"$@\" || exit $?\n\
             fi\n\
             WT_PWD=\"$(pwd -P)\"\n\
             PROJ_WT_RAW='{proj_raw}'\n\
             PROJ_WT_CANON='{proj_canon}'\n\
             case \"$WT_PWD\" in\n\
               \"$PROJ_WT_RAW\"/*|\"$PROJ_WT_CANON\"/*) ;;\n\
               *) exit 0 ;;\n\
             esac\n\
             REPO_ROOT='{repo}'\n\
             mkdir -p \"$REPO_ROOT/.scratch\"\n\
             EXCLUDE_FILE=\"$(git rev-parse --git-path info/exclude 2>/dev/null)\"\n\
             if [ -n \"$EXCLUDE_FILE\" ]; then\n\
               case \"$EXCLUDE_FILE\" in\n\
                 /*) ;;\n\
                 *) EXCLUDE_FILE=\"$WT_PWD/$EXCLUDE_FILE\" ;;\n\
               esac\n\
               mkdir -p \"$(dirname -- \"$EXCLUDE_FILE\")\"\n\
               touch \"$EXCLUDE_FILE\"\n\
             fi\n\
             for entry in \"$REPO_ROOT\"/* \"$REPO_ROOT\"/.*; do\n\
               [ -e \"$entry\" ] || continue\n\
               name=\"$(basename -- \"$entry\")\"\n\
               case \"$name\" in\n\
                 .|..|.git|.pi{exclude_case}) continue ;;\n\
               esac\n\
               if git -C \"$REPO_ROOT\" check-ignore -q -- \"$name\" 2>/dev/null; then\n\
                 if [ ! -e \"$WT_PWD/$name\" ] && [ ! -L \"$WT_PWD/$name\" ]; then\n\
                   ln -s \"$REPO_ROOT/$name\" \"$WT_PWD/$name\"\n\
                 fi\n\
                 if [ -n \"$EXCLUDE_FILE\" ]; then\n\
                   grep -qxF \"/$name\" \"$EXCLUDE_FILE\" || printf '/%s\\n' \"$name\" >> \"$EXCLUDE_FILE\"\n\
                   grep -qxF \"/$name/\" \"$EXCLUDE_FILE\" || printf '/%s/\\n' \"$name\" >> \"$EXCLUDE_FILE\"\n\
                 fi\n\
               fi\n\
             done\n\
             exit 0\n",
            proj_raw = project_wt_dir.to_string_lossy().replace('\'', "'\\''"),
            proj_canon = canonical_project_wt.to_string_lossy().replace('\'', "'\\''"),
            repo = canonical_repo.to_string_lossy().replace('\'', "'\\''"),
            exclude_case = if excludes.is_empty() {
                String::new()
            } else {
                format!(
                    "|{}",
                    self.exclude_symlinks
                        .iter()
                        .map(|s| s.replace('\'', ""))
                        .collect::<Vec<_>>()
                        .join("|")
                )
            },
        );

        std::fs::write(&hook_path, script)
            .map_err(|source| WorktreeError::io(&hook_path, source))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook_path)
                .map_err(|source| WorktreeError::io(&hook_path, source))?
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook_path, perms)
                .map_err(|source| WorktreeError::io(&hook_path, source))?;
        }

        Ok(())
    }

    /// Surgically removes brief-owned worktrees under `<worktrees_dir>/<project_id>/<brief_id>-*`
    /// (including `<brief_id>-subagents` and `<brief_id>-*.stale-*`), brief-owned `pi-worktree-*`
    /// checkouts, the managed symlink `$HOME/worktrees/<brief_id>-integration`, any checked-out
    /// `refs/heads/pi-subagents/*` branches, runs `git worktree prune`, and optionally deletes
    /// `panel/<brief_id>/integration`.
    ///
    /// Returns a structured [`WorktreeCleanupOutcome`] so no failure is silently swallowed.
    /// Never touches sibling briefs or unmanaged developer worktrees (`ADR-0016`, `ADR-0024`).
    pub async fn cleanup_brief_worktrees(
        &self,
        project_id: &str,
        brief_id: &str,
        extra_subagent_paths: &[PathBuf],
        include_integration: bool,
        delete_integration_branch: bool,
    ) -> Result<WorktreeCleanupOutcome, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_identifier("brief_id", brief_id)?;
        let mut outcome = WorktreeCleanupOutcome::default();
        let integration_path = self.integration_worktree_path(project_id, brief_id)?;
        let container_path = self.subagent_container_path(project_id, brief_id)?;
        let nested_container_path = self.nested_subagent_container_path(project_id, brief_id)?;
        let nested_worktrees_root = self.worktrees_dir.join(project_id).join(WORKTREES_DIR);
        let managed_symlink = self.managed_subagent_symlink_path(brief_id)?;
        let project_wt_dir = self.worktrees_dir.join(project_id);
        let brief_prefix = format!("{brief_id}-");
        let integration_dir_name = format!("{brief_id}-integration");
        let branch_prefix = format!("refs/heads/{PANEL_BRANCH_PREFIX}/{brief_id}/");
        let canonical_repo = self
            .repo_root
            .canonicalize()
            .unwrap_or_else(|_| self.repo_root.clone());
        let canonical_container = container_path
            .canonicalize()
            .unwrap_or_else(|_| container_path.clone());
        let canonical_nested_container = nested_container_path
            .canonicalize()
            .unwrap_or_else(|_| nested_container_path.clone());
        let canonical_integration = integration_path
            .canonicalize()
            .unwrap_or_else(|_| integration_path.clone());

        let mut child_targets: Vec<PathBuf> = Vec::new();
        let mut top_targets: Vec<PathBuf> = Vec::new();
        let mut subagent_branches: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();

        let push_unique = |list: &mut Vec<PathBuf>, candidate: PathBuf| {
            let cand_canon = candidate
                .canonicalize()
                .unwrap_or_else(|_| candidate.clone());
            if cand_canon == canonical_repo {
                return;
            }
            if !include_integration
                && (cand_canon == canonical_integration || candidate == integration_path)
            {
                return;
            }
            if !list.iter().any(|existing| {
                existing == &candidate
                    || existing.canonicalize().unwrap_or_else(|_| existing.clone()) == cand_canon
            }) {
                list.push(candidate);
            }
        };

        // 1. Collect `pi-worktree-*` children inside legacy `<brief_id>-subagents` and native
        //    nested `worktrees/<brief_id>-integration`.
        for c_path in [&container_path, &nested_container_path] {
            if c_path.is_dir() {
                if let Ok(entries) = std::fs::read_dir(c_path) {
                    for entry in entries.flatten() {
                        push_unique(&mut child_targets, entry.path());
                    }
                }
            }
        }

        // 2. Collect top-level `<brief_id>-*` (including `-subagents` and `.stale-*`) under project worktrees dir.
        if project_wt_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&project_wt_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with(&brief_prefix) {
                        push_unique(&mut top_targets, entry.path());
                    }
                }
            }
        }

        // 3. Inspect registered git worktrees to locate brief-owned `pi-worktree-*` checkouts
        //    and any `refs/heads/pi-subagents/*` branches checked out by them.
        if let Ok(porcelain) = git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "list", "--porcelain"],
        )
        .await
        {
            for (wt_path, wt_branch) in parse_porcelain_worktrees(&porcelain) {
                let wt_canon = wt_path.canonicalize().unwrap_or_else(|_| wt_path.clone());
                let file_name = wt_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let parent_name = wt_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let under_project_brief =
                    wt_path.starts_with(&project_wt_dir) && file_name.starts_with(&brief_prefix);
                let under_container = wt_canon.starts_with(&canonical_container)
                    || wt_path.starts_with(&container_path)
                    || wt_canon.starts_with(&canonical_nested_container)
                    || wt_path.starts_with(&nested_container_path);
                let is_brief_pi_wt = file_name.starts_with("pi-worktree-")
                    && (parent_name == integration_dir_name
                        || wt_path.starts_with(&integration_path)
                        || under_container
                        || wt_branch
                            .as_deref()
                            .is_some_and(|b| b.starts_with(&branch_prefix))
                        || extra_subagent_paths.iter().any(|extra| {
                            extra == &wt_path
                                || (extra.exists()
                                    && wt_path.exists()
                                    && extra.canonicalize().ok() == wt_path.canonicalize().ok())
                        }));
                if under_container || is_brief_pi_wt {
                    if let Some(short) = wt_branch
                        .as_deref()
                        .and_then(|b| b.strip_prefix("refs/heads/"))
                    {
                        if short.starts_with("pi-subagents/") {
                            subagent_branches.insert(short.to_string());
                        }
                    }
                    push_unique(&mut child_targets, wt_path);
                } else if under_project_brief {
                    push_unique(&mut top_targets, wt_path);
                }
            }
        }

        // 4. Extra recorded subagent paths.
        for extra in extra_subagent_paths {
            let file_name = extra
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if file_name.starts_with("pi-worktree-")
                || extra.starts_with(&project_wt_dir)
                || extra.starts_with(&integration_path)
                || extra.starts_with(&container_path)
                || extra.starts_with(&nested_container_path)
            {
                push_unique(&mut child_targets, extra.clone());
            }
        }

        // Remove child `pi-worktree-*` checkouts first so `<brief_id>-subagents` can be removed cleanly.
        for target in child_targets {
            if let Err(failure) =
                force_remove_git_worktree(&self.repo_root, &self.git_program, &target).await
            {
                outcome.failed_paths.push(failure);
            }
        }

        // Remove top-level `<brief_id>-*` worktrees and `<brief_id>-subagents`.
        for target in top_targets {
            if !include_integration
                && (target == container_path
                    || target.canonicalize().unwrap_or_else(|_| target.clone())
                        == canonical_container)
            {
                continue;
            }
            if let Err(failure) =
                force_remove_git_worktree(&self.repo_root, &self.git_program, &target).await
            {
                outcome.failed_paths.push(failure);
            }
        }

        // Remove native nested `worktrees/<brief_id>-integration` container and prune empty parent.
        if include_integration {
            if path_exists_or_symlink(&nested_container_path) {
                if let Err(failure) = force_remove_git_worktree(
                    &self.repo_root,
                    &self.git_program,
                    &nested_container_path,
                )
                .await
                {
                    outcome.failed_paths.push(failure);
                }
            }
            remove_dir_if_empty(&nested_worktrees_root);
        }

        // Remove managed symlink `$HOME/worktrees/<brief_id>-integration` (never delete an
        // unmanaged non-symlink directory here unless it is empty).
        if include_integration {
            if let Some(symlink_path) = managed_symlink {
                match std::fs::symlink_metadata(&symlink_path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if let Err(err) = std::fs::remove_file(&symlink_path) {
                            outcome.failed_paths.push((
                                symlink_path,
                                format!("remove managed symlink failed: {err}"),
                            ));
                        }
                    }
                    Ok(meta) if meta.file_type().is_dir() => {
                        // Legacy plain dir: only remove if empty so we never delete unmanaged work.
                        if std::fs::read_dir(&symlink_path).is_ok_and(|mut it| it.next().is_none())
                        {
                            let _ = std::fs::remove_dir(&symlink_path);
                        }
                    }
                    _ => {}
                }
            }
        }

        let _ = git(&self.repo_root, &self.git_program, &["worktree", "prune"]).await;

        // 5. Delete collected `refs/heads/pi-subagents/*` branches.
        for branch in subagent_branches {
            if let Err(failure) = self.delete_branch_if_exists(&branch).await {
                outcome.failed_branches.push(failure);
            }
        }

        // 6. Optionally delete `panel/<brief_id>/integration`.
        if delete_integration_branch {
            let branch = self.integration_branch(brief_id)?;
            if let Err(failure) = self.delete_branch_if_exists(&branch).await {
                outcome.failed_branches.push(failure);
            }
        }

        Ok(outcome)
    }

    async fn delete_branch_if_exists(&self, branch: &str) -> Result<(), (String, String)> {
        let reference = format!("refs/heads/{branch}");
        match self.branch_exists(&reference).await {
            Ok(true) => {
                if let Err(err) = git(
                    &self.repo_root,
                    &self.git_program,
                    &["branch", "-D", branch],
                )
                .await
                {
                    return Err((branch.to_string(), err.to_string()));
                }
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(err) => Err((branch.to_string(), err.to_string())),
        }
    }

    /// Force-remove a single path using the unified cleanup pipeline (`ADR-0024`).
    pub async fn force_remove_path(&self, path: &Path) -> Result<(), (PathBuf, String)> {
        force_remove_git_worktree(&self.repo_root, &self.git_program, path).await
    }

    /// Validate that a `RetryWorktreeCleanup` target path stays strictly inside this project's
    /// managed worktree root or `$HOME/worktrees/<brief_id>-integration` managed symlink boundary.
    pub fn validate_retry_cleanup_path(
        &self,
        project_id: &str,
        brief_id: Option<&str>,
        candidate: &Path,
    ) -> bool {
        if !candidate.is_absolute()
            || candidate
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return false;
        }
        let project_wt_dir = self.worktrees_dir.join(project_id);
        let project_canon = project_wt_dir
            .canonicalize()
            .unwrap_or_else(|_| project_wt_dir.clone());
        let cand_canon = candidate
            .canonicalize()
            .unwrap_or_else(|_| candidate.to_path_buf());

        // Inside `<worktrees_dir>/<project_id>/` (strict descendant, never the project root itself).
        if (candidate.starts_with(&project_wt_dir) && candidate != project_wt_dir)
            || (cand_canon.starts_with(&project_canon) && cand_canon != project_canon)
        {
            return true;
        }

        // Exact managed symlink `$HOME/worktrees/<brief_id>-integration`.
        if let Some(home_dir) = &self.home_dir {
            let home_wt = home_dir.join("worktrees");
            if let Some(bid) = brief_id {
                if candidate == home_wt.join(format!("{bid}-integration")) {
                    return true;
                }
            } else if candidate.parent() == Some(home_wt.as_path())
                && candidate
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-integration"))
            {
                return true;
            }
        }

        false
    }

    /// Retry removing residual paths (strictly validated within managed bounds) and managed
    /// branches (`panel/*` or `pi-subagents/*`). If `brief_id` is given, also retries any
    /// `<brief_id>-*.stale-*` siblings under `<worktrees_dir>/<project_id>/`.
    pub async fn retry_cleanup(
        &self,
        project_id: &str,
        brief_id: Option<&str>,
        target_paths: &[PathBuf],
        target_branches: &[String],
    ) -> Result<WorktreeCleanupOutcome, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        if let Some(bid) = brief_id {
            validate_identifier("brief_id", bid)?;
        }
        let mut outcome = WorktreeCleanupOutcome::default();
        let mut unique_paths: Vec<PathBuf> = Vec::new();

        for path in target_paths {
            if !self.validate_retry_cleanup_path(project_id, brief_id, path) {
                outcome.failed_paths.push((
                    path.clone(),
                    "rejected retry cleanup path outside managed worktree bounds".to_string(),
                ));
                continue;
            }
            if !unique_paths.contains(path) {
                unique_paths.push(path.clone());
            }
        }

        if let Some(bid) = brief_id {
            let project_wt_dir = self.worktrees_dir.join(project_id);
            let brief_prefix = format!("{bid}-");
            if project_wt_dir.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&project_wt_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with(&brief_prefix) && name.contains(".stale-") {
                            let p = entry.path();
                            if !unique_paths.contains(&p) {
                                unique_paths.push(p);
                            }
                        }
                    }
                }
            }
        }

        for path in unique_paths {
            if path_exists_or_symlink(&path) {
                if let Err(failure) =
                    force_remove_git_worktree(&self.repo_root, &self.git_program, &path).await
                {
                    outcome.failed_paths.push(failure);
                }
            }
        }

        let _ = git(&self.repo_root, &self.git_program, &["worktree", "prune"]).await;

        for branch in target_branches {
            let allowed = branch.starts_with(&format!("{PANEL_BRANCH_PREFIX}/"))
                || branch.starts_with("pi-subagents/");
            if !allowed {
                outcome.failed_branches.push((
                    branch.clone(),
                    "rejected retry cleanup branch outside panel/ or pi-subagents/ namespace"
                        .to_string(),
                ));
                continue;
            }
            if let Err(failure) = self.delete_branch_if_exists(branch).await {
                outcome.failed_branches.push(failure);
            }
        }

        Ok(outcome)
    }

    /// Reconcile mark-and-sweep orphan GC (`ADR-0024` D-WR4).
    ///
    /// Runs `git worktree prune`, sweeps unretained managed `<brief_id>-*` directories under
    /// `<worktrees_dir>/<project_id>/` (including unknown brief IDs, `.stale-*`, and idle
    /// `*-acceptance` / `*-finalize` / `*-stage2-*`), and removes corresponding managed
    /// `$HOME/worktrees/<brief_id>-integration` symlinks when no local active session owns them.
    /// NEVER deletes unmanaged `$HOME/worktrees/<repo_name>/pi-worktree-*` directories.
    pub async fn reconcile_sweep_orphans(
        &self,
        project_id: &str,
        retained_briefs: &std::collections::BTreeSet<String>,
        active_briefs: &std::collections::BTreeSet<String>,
    ) -> WorktreeCleanupOutcome {
        let mut outcome = WorktreeCleanupOutcome::default();
        if validate_identifier("project_id", project_id).is_err() {
            return outcome;
        }
        let _ = git(&self.repo_root, &self.git_program, &["worktree", "prune"]).await;

        let project_wt_dir = self.worktrees_dir.join(project_id);
        let nested_worktrees_root = project_wt_dir.join(WORKTREES_DIR);
        let mut sweep_briefs: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut extra_paths: Vec<PathBuf> = Vec::new();

        if project_wt_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&project_wt_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let path = entry.path();
                    if name == WORKTREES_DIR {
                        continue;
                    }
                    if is_stale_path(&path) {
                        let owner = extract_managed_brief_id(&name);
                        let is_active = owner.as_deref().is_some_and(|b| active_briefs.contains(b));
                        if !is_active {
                            extra_paths.push(path);
                        }
                        continue;
                    }
                    if let Some(brief_id) = extract_managed_brief_id(&name) {
                        if active_briefs.contains(&brief_id) {
                            continue;
                        }
                        if !retained_briefs.contains(&brief_id) {
                            sweep_briefs.insert(brief_id);
                        } else if is_transient_worktree_suffix(&name, &brief_id) {
                            // Idle transient auxiliary worktrees for a retained brief are safe to clean.
                            extra_paths.push(path);
                        }
                    }
                }
            }
        }

        // Scan native nested `<project_wt_dir>/worktrees/<brief_id>-integration` containers.
        if nested_worktrees_root.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&nested_worktrees_root) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let path = entry.path();
                    if is_stale_path(&path) {
                        let owner = extract_managed_brief_id(&name);
                        let is_active = owner.as_deref().is_some_and(|b| active_briefs.contains(b));
                        if !is_active {
                            extra_paths.push(path);
                        }
                        continue;
                    }
                    if let Some(brief_id) = extract_managed_brief_id(&name) {
                        if active_briefs.contains(&brief_id) || retained_briefs.contains(&brief_id)
                        {
                            continue;
                        }
                        sweep_briefs.insert(brief_id);
                    }
                }
            }
        }

        // Also check managed symlinks and legacy empty `<brief_id>-integration` dirs under `$HOME/worktrees/`.
        if let Some(home_dir) = &self.home_dir {
            let home_wt = home_dir.join("worktrees");
            if home_wt.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&home_wt) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let Ok(meta) = std::fs::symlink_metadata(&path) else {
                            continue;
                        };
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let Some(brief_id) = name.strip_suffix("-integration") else {
                            continue;
                        };
                        if active_briefs.contains(brief_id) || retained_briefs.contains(brief_id) {
                            continue;
                        }
                        if meta.file_type().is_symlink() {
                            let target = std::fs::read_link(&path).ok();
                            let belongs_to_project = target.as_ref().is_some_and(|t| {
                                t.starts_with(&project_wt_dir)
                                    || t.starts_with(
                                        project_wt_dir
                                            .canonicalize()
                                            .unwrap_or_else(|_| project_wt_dir.clone()),
                                    )
                            });
                            if belongs_to_project {
                                sweep_briefs.insert(brief_id.to_string());
                            }
                        } else if meta.file_type().is_dir() {
                            // Legacy plain directory: ONLY remove if completely empty so we never
                            // touch unmanaged work or `~/worktrees/<repo_name>/pi-worktree-*`.
                            remove_dir_if_empty(&path);
                        }
                    }
                }
            }
        }

        for brief_id in sweep_briefs {
            if let Ok(sub_outcome) = self
                .cleanup_brief_worktrees(project_id, &brief_id, &[], true, true)
                .await
            {
                outcome.merge(sub_outcome);
            }
        }

        for path in extra_paths {
            if path_exists_or_symlink(&path) {
                if let Err(failure) =
                    force_remove_git_worktree(&self.repo_root, &self.git_program, &path).await
                {
                    outcome.failed_paths.push(failure);
                }
            }
        }

        // Remove empty native nested `worktrees/` parent directory once swept.
        remove_dir_if_empty(&nested_worktrees_root);

        let _ = git(&self.repo_root, &self.git_program, &["worktree", "prune"]).await;

        // Collect dangling `refs/heads/pi-subagents/*` branches not checked out in any worktree.
        // Do NOT auto-delete them; surface via `outcome.failed_branches` so the Commander can
        // confirm deletion through the existing `WorktreeCleanupFailed` Retry Cleanup button.
        let mut active_branches = std::collections::BTreeSet::new();
        if let Ok(porcelain) = git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "list", "--porcelain"],
        )
        .await
        {
            for (_wt_path, wt_branch) in parse_porcelain_worktrees(&porcelain) {
                if let Some(b) = wt_branch {
                    active_branches.insert(b);
                }
            }
        }
        if let Ok(refs_out) = git(
            &self.repo_root,
            &self.git_program,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/pi-subagents/",
            ],
        )
        .await
        {
            for line in refs_out.lines() {
                let refname = line.trim();
                if refname.is_empty() || active_branches.contains(refname) {
                    continue;
                }
                let short = refname.strip_prefix("refs/heads/").unwrap_or(refname);
                if !outcome.failed_branches.iter().any(|(b, _)| b == short) {
                    outcome.failed_branches.push((
                        short.to_string(),
                        "dangling pi-subagents branch awaiting manual Retry Cleanup confirmation"
                            .to_string(),
                    ));
                }
            }
        }

        outcome
    }

    /// Ensure `panel/<brief_id>/integration` exists at `base_sha`, creating it when absent.
    ///
    /// Idempotent by design: several Stage 3 tickets may race to create the branch, and the second
    /// caller must not reset a pointer that already carries merged work.
    pub async fn ensure_integration_branch(
        &self,
        brief_id: &str,
        base_sha: &str,
    ) -> Result<String, WorktreeError> {
        let branch = self.integration_branch(brief_id)?;
        let reference = format!("refs/heads/{branch}");
        if self.branch_exists(&reference).await? {
            return Ok(branch);
        }
        self.resolve_commit(base_sha).await?;
        git(
            &self.repo_root,
            &self.git_program,
            &["branch", &branch, base_sha],
        )
        .await?;
        Ok(branch)
    }

    /// Point `panel/<brief_id>/integration` at `base_sha`, creating **or resetting** it.
    ///
    /// `M4-T4` AC1 says Stage 3 "creates or resets" the requirement's integration branch, and the
    /// two operations are different intents: [`Self::ensure_integration_branch`] resumes a run
    /// (never discarding landed tickets), while this one starts a fresh run at the current base. A
    /// reset is a compare-and-swap of the ref, so it cannot lose a commit that landed between the
    /// caller reading the branch and this call — the caller's `expected_head` is the guard.
    pub async fn reset_integration_branch(
        &self,
        brief_id: &str,
        base_sha: &str,
        expected_head: Option<&str>,
    ) -> Result<String, WorktreeError> {
        let branch = self.integration_branch(brief_id)?;
        let reference = format!("refs/heads/{branch}");
        self.resolve_commit(base_sha).await?;
        match expected_head {
            Some(expected) => {
                git(
                    &self.repo_root,
                    &self.git_program,
                    &["update-ref", &reference, base_sha, expected],
                )
                .await?;
            }
            None => {
                git(
                    &self.repo_root,
                    &self.git_program,
                    &["update-ref", &reference, base_sha],
                )
                .await?;
            }
        }
        Ok(branch)
    }

    /// Create a detached read-only snapshot worktree at `head_commit_sha` for one Stage 2 round.
    ///
    /// The returned guard owns the snapshot: [`ReadOnlyWorktreeGuard::release`] restores the write
    /// bits and removes the worktree, and dropping the guard schedules the same teardown off the
    /// Tokio worker threads so an aborted or panicking round never leaks a read-only checkout.
    pub async fn create_readonly_snapshot(
        &self,
        project_id: &str,
        brief_id: &str,
        kind: &str,
        head_commit_sha: &str,
        round: u32,
    ) -> Result<ReadOnlyWorktreeGuard, WorktreeError> {
        let path = self.snapshot_path(project_id, brief_id, kind, round)?;
        self.resolve_commit(head_commit_sha).await?;
        let lock = self.snapshot_lock(&path);
        let _guard = lock.lock().await;
        let generation = self.bump_snapshot_generation(&path);
        self.prepare_worktree_dir(&path).await?;
        let path_str = path_arg(&path)?;
        git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "add", "--detach", path_str, head_commit_sha],
        )
        .await?;

        let guard = ReadOnlyWorktreeGuard {
            manager: self.clone(),
            path: path.clone(),
            project_id: project_id.to_string(),
            brief_id: brief_id.to_string(),
            kind: kind.to_string(),
            round,
            head_commit_sha: head_commit_sha.to_string(),
            generation,
            released: false,
        };
        let lock_path = path.clone();
        let scratch_src = self.repo_root.join(".scratch");
        let scratch_dst = path.join(".scratch");
        let read_only = tokio::task::spawn_blocking(move || {
            if scratch_src.is_dir() {
                copy_dir_skip_symlinks(&scratch_src, &scratch_dst)?;
            }
            make_tree_read_only(&lock_path)
        })
        .await
        .map_err(|error| WorktreeError::io(&path, std::io::Error::other(error.to_string())))?;
        if let Err(error) = read_only {
            // A half-locked tree is worse than no tree: undo the checkout before reporting.
            let restore_path = path.clone();
            let _ =
                tokio::task::spawn_blocking(move || restore_tree_write_permissions(&restore_path))
                    .await;
            let _ = self.remove_worktree(&path).await;
            return Err(error);
        }
        Ok(guard)
    }

    /// Create (or reattach) the Stage 3 worktree `panel/<brief_id>/<ticket_id>`.
    ///
    /// A ticket branch is cut from the requirement's integration branch, which
    /// [`Self::ensure_integration_branch`] must have created first.
    pub async fn create_ticket_worktree(
        &self,
        project_id: &str,
        brief_id: &str,
        ticket_id: &str,
    ) -> Result<TicketWorktreeGuard, WorktreeError> {
        let branch = self.ticket_branch(brief_id, ticket_id)?;
        let path = self.ticket_worktree_path(project_id, brief_id, ticket_id)?;
        self.prepare_worktree_dir(&path).await?;
        let path_str = path_arg(&path)?;
        if self.branch_exists(&format!("refs/heads/{branch}")).await? {
            git(
                &self.repo_root,
                &self.git_program,
                &["worktree", "add", path_str, &branch],
            )
            .await?;
        } else {
            let base = self.integration_branch(brief_id)?;
            git(
                &self.repo_root,
                &self.git_program,
                &["worktree", "add", "-b", &branch, path_str, &base],
            )
            .await?;
        }
        Ok(TicketWorktreeGuard {
            manager: self.clone(),
            path,
            branch,
        })
    }

    /// Verify `commit` resolves to a commit in this repository, so a bad SHA fails here with a
    /// clear error instead of as an opaque `git worktree add` failure.
    async fn resolve_commit(&self, commit: &str) -> Result<(), WorktreeError> {
        if commit.trim().is_empty() {
            return Err(WorktreeError::InvalidArgument {
                field: "head_commit_sha",
                value: commit.to_string(),
                detail: "an empty commit cannot be checked out".to_string(),
            });
        }
        let expression = format!("{commit}^{{commit}}");
        git(
            &self.repo_root,
            &self.git_program,
            &["rev-parse", "--verify", "--quiet", &expression],
        )
        .await
        .map(|_| ())
        .map_err(|error| match error {
            WorktreeError::Git { stderr, .. } => WorktreeError::UnknownCommit {
                repo_root: self.repo_root.clone(),
                commit: commit.to_string(),
                detail: stderr,
            },
            other => other,
        })
    }

    async fn branch_exists(&self, reference: &str) -> Result<bool, WorktreeError> {
        let output = Command::new(&self.git_program)
            .arg("-C")
            .arg(&self.repo_root)
            .args(["show-ref", "--verify", "--quiet", reference])
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|source| WorktreeError::io(&self.git_program, source))?;
        match output.status.code() {
            Some(0) => Ok(true),
            // `show-ref --verify --quiet` exits 1 for an absent ref: that is an answer, not a
            // failure, and is the only reason this call is not the plain `git` helper.
            Some(1) => Ok(false),
            _ => Err(WorktreeError::Git {
                command: format!("git show-ref --verify {reference}"),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            }),
        }
    }

    /// Make `path` available for a fresh `git worktree add`, reclaiming a leftover from a crash.
    async fn prepare_worktree_dir(&self, path: &Path) -> Result<(), WorktreeError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| WorktreeError::io(parent, source))?;
        }
        if !path_exists_or_symlink(path) {
            return Ok(());
        }
        match force_remove_git_worktree(&self.repo_root, &self.git_program, path).await {
            Ok(()) => Ok(()),
            Err((failed_path, err)) if !path_exists_or_symlink(path) => {
                // Moved aside to `.stale-<unix_ms>`: original path is now free for rebuild.
                // Subsequent cleanup / Reconcile GC will retry and report the `.stale-*` entry.
                eprintln!(
                    "panel-worker: moved unremovable worktree `{}` aside to `{}` ({err})",
                    path.display(),
                    failed_path.display()
                );
                Ok(())
            }
            Err((failed_path, err)) => {
                Err(WorktreeError::io(failed_path, std::io::Error::other(err)))
            }
        }
    }

    /// Remove one worktree directory and its registration using the unified forced cleanup
    /// pipeline (`ADR-0024`).
    pub async fn remove_worktree(&self, path: &Path) -> Result<(), WorktreeError> {
        force_remove_git_worktree(&self.repo_root, &self.git_program, path)
            .await
            .map_err(|(failed_path, err)| {
                if err.contains("git worktree remove") {
                    WorktreeError::Git {
                        command: format!(
                            "git worktree remove --force --force {}",
                            failed_path.display()
                        ),
                        status: None,
                        stderr: err,
                    }
                } else {
                    WorktreeError::io(failed_path, std::io::Error::other(err))
                }
            })
    }
}

/// Extract the owning `brief_id` from a managed directory name under `<worktrees_dir>/<project_id>/`.
fn extract_managed_brief_id(raw_name: &str) -> Option<String> {
    let name = raw_name.split(".stale-").next().unwrap_or(raw_name);
    for suffix in ["-integration", "-subagents", "-acceptance", "-finalize"] {
        if let Some(bid) = name.strip_suffix(suffix) {
            if !bid.is_empty() {
                return Some(bid.to_string());
            }
        }
    }
    if let Some((bid, _rest)) = name.split_once("-stage2-") {
        if !bid.is_empty() {
            return Some(bid.to_string());
        }
    }
    None
}

fn is_transient_worktree_suffix(name: &str, brief_id: &str) -> bool {
    let rest = name
        .strip_prefix(brief_id)
        .and_then(|s| s.strip_prefix('-'))
        .unwrap_or("");
    rest == "acceptance" || rest == "finalize" || rest.starts_with(SNAPSHOT_DIR_PREFIX)
}

fn parse_porcelain_worktrees(porcelain: &str) -> Vec<(PathBuf, Option<String>)> {
    let mut entries = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;
    for line in porcelain.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(path) = current_path.take() {
                entries.push((path, current_branch.take()));
            }
            current_branch = None;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("worktree ") {
            if let Some(path) = current_path.take() {
                entries.push((path, current_branch.take()));
            }
            current_path = Some(PathBuf::from(rest));
            current_branch = None;
        } else if let Some(rest) = trimmed.strip_prefix("branch ") {
            current_branch = Some(rest.to_string());
        }
    }
    if let Some(path) = current_path {
        entries.push((path, current_branch));
    }
    entries
}

fn validate_round(round: u32) -> Result<(), WorktreeError> {
    if round == 0 {
        return Err(WorktreeError::InvalidArgument {
            field: "round",
            value: round.to_string(),
            detail: "Stage 2 rounds are 1-based, matching `proposal_round`".to_string(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Guards
// ---------------------------------------------------------------------------

/// A live Stage 2 read-only snapshot worktree.
///
/// Held for the whole round; [`Self::release`] is the teardown the spec requires
/// (`chmod -R u+w` *then* `git worktree remove --force`). `Drop` is the safety net for a caller
/// that returns early, is aborted, or panics: when a Tokio runtime is active it schedules the
/// restore-and-remove off the worker threads (`spawn_blocking` / background task, guarded by a
/// per-path generation counter so it never races a subsequent snapshot at the same path), keeping
/// worker threads unblocked while still cleaning up orphaned checkouts.
#[derive(Debug)]
pub struct ReadOnlyWorktreeGuard {
    manager: WorktreeManager,
    path: PathBuf,
    project_id: String,
    brief_id: String,
    kind: String,
    round: u32,
    head_commit_sha: String,
    generation: u64,
    released: bool,
}

impl ReadOnlyWorktreeGuard {
    /// The detached checkout the Stage 2 session runs in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The project the snapshot belongs to.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// The requirement brief the snapshot belongs to.
    pub fn brief_id(&self) -> &str {
        &self.brief_id
    }

    /// The Stage 2 kind (`explore` or `compare`) the snapshot belongs to.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The Stage 2 round the snapshot was cut for.
    pub fn round(&self) -> u32 {
        self.round
    }

    /// The commit the snapshot is detached at.
    pub fn head_commit_sha(&self) -> &str {
        &self.head_commit_sha
    }

    /// Restore write bits, then remove the worktree.
    ///
    /// Order matters: [`restore_tree_write_permissions`] must run first, or Git cannot unlink the
    /// snapshot's entries and the removal fails with `EACCES`.
    ///
    /// On failure `released` stays `false`, so `Drop` still runs its safety net: the safety net
    /// must not be switched off by the very failure it exists for.
    pub async fn release(mut self) -> Result<(), WorktreeError> {
        let lock = self.manager.snapshot_lock(&self.path);
        let _guard = lock.lock().await;
        if self.path.exists() {
            let restore_path = self.path.clone();
            tokio::task::spawn_blocking(move || restore_tree_write_permissions(&restore_path))
                .await
                .map_err(|error| {
                    WorktreeError::io(&self.path, std::io::Error::other(error.to_string()))
                })??;
            self.manager.remove_worktree(&self.path).await?;
        }
        self.released = true;
        Ok(())
    }
}

impl Drop for ReadOnlyWorktreeGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let manager = self.manager.clone();
        let path = self.path.clone();
        let generation = self.generation;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // Never block a Tokio worker thread with recursive `chmod` or a `git` subprocess:
            // hand the cleanup to the runtime so `restore_tree_write_permissions` runs on the
            // blocking pool and `remove_worktree` runs asynchronously. The generation check under
            // the per-path mutex ensures a later snapshot on the same path is never deleted.
            handle.spawn(async move {
                let lock = manager.snapshot_lock(&path);
                let _guard = lock.lock().await;
                if manager.snapshot_generation(&path) != generation || !path.exists() {
                    return;
                }
                let restore_path = path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    restore_tree_write_permissions(&restore_path)
                })
                .await;
                let _ = manager.remove_worktree(&path).await;
            });
        } else if path.exists() {
            let _ = restore_tree_write_permissions(&path);
            let _ = remove_worktree_blocking(&manager.repo_root, &manager.git_program, &path);
        }
    }
}

/// Synchronous worktree removal fallback used only when a `ReadOnlyWorktreeGuard` is dropped
/// outside any Tokio runtime.
fn remove_worktree_blocking(
    repo_root: &Path,
    git_program: &Path,
    path: &Path,
) -> Result<(), WorktreeError> {
    let path_str = path_arg(path)?;
    let status = std::process::Command::new(git_program)
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "remove", "--force", path_str])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if status.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
        let _ = std::process::Command::new(git_program)
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "prune"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    Ok(())
}

/// A live Stage 3 ticket worktree on `panel/<brief_id>/<ticket_id>`.
///
/// Unlike the read-only snapshot, a ticket worktree holds work that is meant to be committed and
/// merged, so it has no `Drop` teardown: discarding it silently would throw away an agent's
/// commits after `release` failed. Removing it is [`Self::release`]'s job, and the branch survives
/// either way.
#[derive(Debug)]
pub struct TicketWorktreeGuard {
    manager: WorktreeManager,
    path: PathBuf,
    branch: String,
}

impl TicketWorktreeGuard {
    /// The checkout the ticket session runs in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The branch the ticket work is committed on.
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Remove the worktree; the branch and its commits stay in the repository.
    pub async fn release(self) -> Result<(), WorktreeError> {
        if !self.path.exists() {
            return Ok(());
        }
        self.manager.remove_worktree(&self.path).await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A real temporary Git repository, so worktree behaviour is exercised against real Git.
    struct TempRepo {
        dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl TempRepo {
        /// `git init` plus one commit containing `src/lib.rs` and `README.md`.
        fn init() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let root = dir.path().join("repo");
            std::fs::create_dir_all(&root).expect("repo dir");
            let repo = Self { dir, root };
            repo.git(&["init", "--initial-branch=main", "--quiet"]);
            repo.write("README.md", "baseline\n");
            repo.write("src/lib.rs", "pub fn baseline() -> u8 {\n    1\n}\n");
            repo.commit_all("initial commit");
            repo
        }

        /// The working tree root, i.e. the `repo_root` a manager is built against.
        fn root(&self) -> &Path {
            &self.root
        }

        /// The temp directory that holds the repository, for worktree roots outside the checkout.
        fn temp_dir(&self) -> &Path {
            self.dir.path()
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(&path, contents).expect("write fixture file");
        }

        fn read(&self, relative: &str) -> String {
            std::fs::read_to_string(self.root.join(relative)).expect("read fixture file")
        }

        fn commit_all(&self, message: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "--quiet", "-m", message]);
            self.head_sha()
        }

        fn head_sha(&self) -> String {
            self.git(&["rev-parse", "HEAD"])
        }

        /// Run a `git` command in the repository and panic on failure, returning trimmed stdout.
        fn git(&self, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.root)
                .args([
                    "-c",
                    "user.name=panel test",
                    "-c",
                    "user.email=panel@example.test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }

        /// The registered worktrees, one per line, as `git worktree list` prints them.
        fn worktrees(&self) -> String {
            self.git(&["worktree", "list"])
        }
    }

    /// True when every write bit of `path` is cleared, i.e. `chmod -R a-w` reached it.
    fn write_bits_cleared(path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & WRITE_BITS
            == 0
    }

    fn manager(repo: &TempRepo) -> WorktreeManager {
        WorktreeManager::with_worktrees_dir(repo.root(), repo.temp_dir().join("worktrees"))
    }

    // -- the WSL `/mnt/[a-z]` guard ---------------------------------------

    #[test]
    fn detects_only_single_letter_mnt_roots() {
        for (path, expected) in [
            ("/mnt/c/Users/alice/repo", Some("/mnt/c")),
            ("/mnt/c", Some("/mnt/c")),
            ("/mnt/d/work", Some("/mnt/d")),
            ("/mnt/wsl/whatever", None),
            ("/mnt/data/repo", None),
            ("/mnt/cc/repo", None),
            ("/mnt/C/repo", None),
            ("/home/alice/mnt/c/repo", None),
            ("/mnt/repo", None),
            ("/mnt", None),
            ("mnt/c/repo", None),
            ("/srv/c/repo", None),
        ] {
            let path = Path::new(path);
            assert_eq!(
                wsl_mount_root(path),
                expected.map(PathBuf::from),
                "mount root of {path:?}"
            );
            assert_eq!(
                is_wsl_mnt_path(path),
                expected.is_some(),
                "is_wsl_mnt_path({path:?})"
            );
        }
    }

    #[test]
    fn the_warning_is_structured_and_names_the_performance_and_lock_risk() {
        let warning = detect_wsl_mnt_path(Path::new("/mnt/c/Users/alice/repo"))
            .expect("a /mnt/c repository is flagged");

        assert_eq!(warning.code, WSL_MNT_WARNING_CODE);
        assert_eq!(warning.mount_root, PathBuf::from("/mnt/c"));
        assert_eq!(warning.drive_letter, 'c');
        assert_eq!(warning.repo_path, PathBuf::from("/mnt/c/Users/alice/repo"));
        assert!(
            warning.message.contains("9P") && warning.message.contains("lock"),
            "the warning must name the 9P performance and locking risk: {}",
            warning.message
        );
        assert!(
            warning.remediation.contains("ext4"),
            "the remediation must point at the native filesystem: {}",
            warning.remediation
        );
        assert_eq!(
            warning.wsl_kernel,
            is_wsl_kernel(&read_proc_version().unwrap_or_default())
        );

        // The daemon logs it, so it has to survive JSON encoding as a structured event.
        let json = serde_json::to_value(&warning).expect("warning serializes");
        assert_eq!(json["code"], WSL_MNT_WARNING_CODE);
        assert_eq!(json["drive_letter"], "c");
        assert_eq!(json["mount_root"], "/mnt/c");

        assert_eq!(detect_wsl_mnt_path(Path::new("/home/alice/src/repo")), None);

        // The daemon's entry point is the manager, which reports the guard for its bound repo.
        let bound =
            WorktreeManager::with_worktrees_dir("/mnt/c/Users/alice/repo", "/tmp/worktrees");
        assert_eq!(
            bound.wsl_warning().map(|warning| warning.mount_root),
            Some(PathBuf::from("/mnt/c"))
        );
        let native = WorktreeManager::with_worktrees_dir("/home/alice/src/repo", "/tmp/worktrees");
        assert_eq!(native.wsl_warning(), None);

        // The daemon's startup hook reports it; the record itself is asserted above.
        assert_eq!(
            bound
                .report_wsl_warning()
                .map(|warning| warning.drive_letter),
            Some('c')
        );
        assert_eq!(native.report_wsl_warning(), None);

        // The structured record the daemon logs is one JSON line.
        let line = warning.to_json_line();
        let parsed: serde_json::Value = serde_json::from_str(&line).expect("one JSON object");
        assert_eq!(parsed["code"], WSL_MNT_WARNING_CODE);
        assert_eq!(parsed["repo_path"], "/mnt/c/Users/alice/repo");
        assert!(
            !line.contains('\n'),
            "one line, so a log record stays one record"
        );
    }

    #[test]
    fn the_mnt_guard_looks_at_the_canonical_path() {
        // The module spec checks the *canonical* repository path, so `.` and `..` segments must not
        // hide a Windows mount from the guard.
        for (path, expected) in [
            ("/mnt/c/Users/alice/repo", "/mnt/c/Users/alice/repo"),
            (
                "/mnt/c/./Users/../Users/alice/repo",
                "/mnt/c/Users/alice/repo",
            ),
            (
                "/mnt/c/Users/alice/repo/../../alice/repo",
                "/mnt/c/Users/alice/repo",
            ),
        ] {
            let warning = detect_wsl_mnt_path(Path::new(path))
                .unwrap_or_else(|| panic!("{path} must be flagged"));
            assert_eq!(
                warning.repo_path,
                PathBuf::from(expected),
                "canonical {path}"
            );
            assert_eq!(warning.mount_root, PathBuf::from("/mnt/c"));
        }
        assert_eq!(
            detect_wsl_mnt_path(Path::new("/home/alice/src/../src/repo")),
            None
        );
    }

    #[test]
    fn a_wsl_kernel_is_recognised_from_the_proc_version_probe() {
        assert!(is_wsl_kernel(
            "Linux version 5.15.90.1-microsoft-standard-WSL2 (x86_64) #1 SMP"
        ));
        assert!(is_wsl_kernel("Linux version 4.4.0-19041-Microsoft ..."));
        assert!(!is_wsl_kernel(
            "Linux version 6.1.0-13-amd64 (debian-kernel@lists.debian.org) #1 SMP"
        ));
        assert!(!is_wsl_kernel(""));
    }

    // -- the read-only snapshot -------------------------------------------

    #[test]
    fn snapshot_paths_follow_the_panel_home_contract() {
        let panel_home = PathBuf::from("/home/alice/.panel");
        let manager = WorktreeManager::from_panel_home(
            Some(panel_home.clone()),
            PathBuf::from("/home/alice/src/repo"),
        )
        .expect("manager with a HOME");
        assert_eq!(
            manager.worktrees_dir(),
            panel_home.join("worktrees"),
            "worktrees live under ~/.panel/worktrees"
        );
        assert_eq!(
            manager
                .snapshot_path("project-7", "brief-42", "explore", 2)
                .expect("snapshot path"),
            panel_home
                .join("worktrees")
                .join("project-7")
                .join("brief-42-stage2-explore-r2"),
            "the snapshot is ~/.panel/worktrees/<project_id>/<brief_id>-stage2-<kind>-r<round>"
        );
        assert_eq!(
            manager
                .snapshot_path("project-7", "brief-42", "compare", 2)
                .expect("compare snapshot path"),
            panel_home
                .join("worktrees")
                .join("project-7")
                .join("brief-42-stage2-compare-r2"),
            "explore and compare get distinct snapshot paths"
        );
        assert_eq!(
            manager.ticket_branch("b1", "T1").expect("branch"),
            "panel/b1/T1"
        );
        assert_eq!(
            manager
                .ticket_worktree_path("project-7", "b1", "T1")
                .expect("ticket path"),
            panel_home.join("worktrees").join("project-7").join("b1-T1"),
            "Stage 3 worktrees are <worktrees>/<project_id>/<brief_id>-<ticket_id>"
        );
        assert_eq!(
            manager.integration_branch("b1").expect("branch"),
            "panel/b1/integration"
        );

        assert!(matches!(
            WorktreeManager::from_panel_home(None, PathBuf::from("/repo")),
            Err(WorktreeError::HomeUnavailable)
        ));
    }

    #[test]
    fn identifiers_and_rounds_that_could_escape_the_worktrees_dir_are_rejected() {
        let manager = WorktreeManager::with_worktrees_dir("/repo", "/worktrees");
        for project_id in ["", ".", "..", "../escape", "a/b", ".hidden", "with space"] {
            assert!(
                matches!(
                    manager.snapshot_path(project_id, "brief-1", "explore", 1),
                    Err(WorktreeError::InvalidArgument {
                        field: "project_id",
                        ..
                    })
                ),
                "project_id {project_id:?} must be rejected"
            );
        }
        assert!(matches!(
            manager.snapshot_path("project-7", "../escape", "explore", 1),
            Err(WorktreeError::InvalidArgument {
                field: "brief_id",
                ..
            })
        ));
        assert!(matches!(
            manager.snapshot_path("project-7", "brief-1", "a/b", 1),
            Err(WorktreeError::InvalidArgument { field: "kind", .. })
        ));
        assert!(matches!(
            manager.snapshot_path("project-7", "brief-1", "explore", 0),
            Err(WorktreeError::InvalidArgument { field: "round", .. })
        ));
        assert!(matches!(
            manager.ticket_worktree_path("project-7", "b1", "../../etc"),
            Err(WorktreeError::InvalidArgument {
                field: "ticket_id",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn create_readonly_snapshot_checks_out_a_detached_read_only_tree() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);

        let guard = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 2)
            .await
            .expect("create the snapshot");

        assert_eq!(
            guard.path(),
            repo.temp_dir()
                .join("worktrees")
                .join("project-7")
                .join("brief-42-stage2-explore-r2")
        );
        assert_eq!(guard.head_commit_sha(), head);
        assert_eq!(guard.round(), 2);
        assert_eq!(guard.project_id(), "project-7");
        assert_eq!(guard.brief_id(), "brief-42");
        assert_eq!(guard.kind(), "explore");

        // Detached at the requested commit, with the committed content.
        let detached = std::process::Command::new("git")
            .arg("-C")
            .arg(guard.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse");
        assert_eq!(String::from_utf8_lossy(&detached.stdout).trim(), head);
        assert_eq!(
            std::fs::read_to_string(guard.path().join("src/lib.rs")).expect("snapshot file"),
            repo.read("src/lib.rs")
        );

        // `chmod -R a-w` on every file and directory, so writes fail with `EACCES`.
        assert!(write_bits_cleared(guard.path()));
        assert!(write_bits_cleared(&guard.path().join("src/lib.rs")));
        assert!(write_bits_cleared(&guard.path().join("src")));
        let create = std::fs::write(guard.path().join("new-file.txt"), "nope");
        assert_eq!(
            create
                .expect_err("creating a file in a read-only snapshot must fail")
                .kind(),
            std::io::ErrorKind::PermissionDenied,
            "the OS must deny the write, not a policy check"
        );
        let modify = std::fs::write(guard.path().join("src/lib.rs"), "tampered");
        assert_eq!(
            modify.expect_err("modifying a file must fail").kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            repo.read("src/lib.rs"),
            "pub fn baseline() -> u8 {\n    1\n}\n",
            "the main working tree is untouched"
        );
    }

    #[tokio::test]
    async fn symlinks_in_the_snapshot_are_never_followed() {
        let repo = TempRepo::init();
        // One tracked symlink pointing outside the repository, and one pointing at nothing.
        let outside = repo.temp_dir().join("outside.txt");
        std::fs::write(&outside, "developer-owned\n").expect("file outside the repo");
        std::os::unix::fs::symlink(&outside, repo.root().join("escape")).expect("symlink out");
        std::os::unix::fs::symlink("missing-target", repo.root().join("dangling"))
            .expect("dangling symlink");
        let head = repo.commit_all("track two symlinks");
        let outside_mode_before = std::fs::metadata(&outside)
            .expect("outside mode")
            .permissions()
            .mode();

        let manager = manager(&repo);
        let guard = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("a tracked symlink must not break the snapshot");

        // The link stays a link, and its target keeps the mode the developer gave it.
        assert!(std::fs::symlink_metadata(guard.path().join("escape"))
            .expect("snapshot link")
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(guard.path().join("dangling"))
            .expect("snapshot dangling link")
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::metadata(&outside)
                .expect("outside mode")
                .permissions()
                .mode(),
            outside_mode_before,
            "chmod -R a-w must not reach a symlink target outside the snapshot"
        );

        guard.release().await.expect("release");
        assert_eq!(
            std::fs::metadata(&outside)
                .expect("outside mode")
                .permissions()
                .mode(),
            outside_mode_before,
            "and restoring the write bits must not reach it either"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).expect("outside content"),
            "developer-owned\n"
        );
    }

    #[tokio::test]
    async fn a_failed_release_leaves_the_tree_reclaimable() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);
        let guard = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("create the snapshot");
        let path = guard.path().to_path_buf();
        let parent = path.parent().expect("snapshot parent").to_path_buf();

        // Without write permission on the parent the directory itself cannot be unlinked, so both
        // `git worktree remove --force` and the `remove_dir_all` fallback fail.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555))
            .expect("lock the snapshot parent");
        let error = guard
            .release()
            .await
            .expect_err("the teardown cannot succeed while the parent is locked");
        assert!(
            matches!(error, WorktreeError::Git { .. }),
            "unexpected: {error:?}"
        );
        // Allow the background `Drop` cleanup to finish its attempt before unlocking the parent.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))
            .expect("unlock the snapshot parent");

        // `released` stayed false, so `Drop` ran its safety net and left the tree writable (or
        // removed it once writable). Either way, the next round on the same deterministic path
        // succeeds cleanly.
        if path.exists() {
            assert!(
                !write_bits_cleared(&path),
                "Drop restored the write bits after the failed release"
            );
        }
        let reclaimed = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("the leftover snapshot is reclaimed");
        reclaimed.release().await.expect("release");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_missing_git_program_is_reported_as_an_io_failure() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo).with_git_program("/nonexistent/git");

        let error = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect_err("a missing git must fail loudly");
        assert!(
            matches!(error, WorktreeError::Io { .. }),
            "unexpected: {error:?}"
        );
    }

    #[tokio::test]
    async fn dropping_an_unreleased_snapshot_cleans_up_off_thread_and_remains_reclaimable() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);
        let path = {
            let guard = manager
                .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
                .await
                .expect("create the snapshot");
            guard.path().to_path_buf()
        };

        // Drop schedules restore-and-remove off the Tokio worker thread, so within a short window
        // the orphaned snapshot and its Git registration disappear completely.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "Drop cleanup never removed {}",
                path.display()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let worktrees = repo.worktrees();
        assert!(
            !worktrees.contains(path.to_str().expect("utf-8")),
            "Drop cleanup pruned the worktree registration too: {worktrees}"
        );

        let recreated = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("a new snapshot on the same path succeeds");
        assert_eq!(recreated.path(), path);
        recreated.release().await.expect("release");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn concurrent_briefs_and_stage_kinds_never_collide_on_snapshots() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);

        let brief_a_explore = manager
            .create_readonly_snapshot("project-7", "brief-a", "explore", &head, 1)
            .await
            .expect("brief-a explore snapshot");
        let brief_b_explore = manager
            .create_readonly_snapshot("project-7", "brief-b", "explore", &head, 1)
            .await
            .expect("brief-b explore snapshot");
        let brief_a_compare = manager
            .create_readonly_snapshot("project-7", "brief-a", "compare", &head, 1)
            .await
            .expect("brief-a compare snapshot");

        assert_ne!(brief_a_explore.path(), brief_b_explore.path());
        assert_ne!(brief_a_explore.path(), brief_a_compare.path());
        assert!(brief_a_explore.path().exists());
        assert!(brief_b_explore.path().exists());
        assert!(brief_a_compare.path().exists());

        // Releasing one brief's snapshot leaves the sibling brief's and compare's intact.
        let brief_b_path = brief_b_explore.path().to_path_buf();
        let brief_a_compare_path = brief_a_compare.path().to_path_buf();
        brief_a_explore
            .release()
            .await
            .expect("release brief-a explore");
        assert!(brief_b_path.exists());
        assert!(brief_a_compare_path.exists());

        brief_b_explore
            .release()
            .await
            .expect("release brief-b explore");
        brief_a_compare
            .release()
            .await
            .expect("release brief-a compare");
    }

    #[tokio::test]
    async fn release_restores_write_bits_before_removing_the_worktree() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);
        let guard = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("create the snapshot");
        let snapshot = guard.path().to_path_buf();

        // Proof that the ordering in `release` is required: Git cannot unlink entries of a tree
        // whose directories are still read-only.
        let premature = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.root())
            .args(["worktree", "remove", "--force"])
            .arg(&snapshot)
            .output()
            .expect("git worktree remove");
        assert!(
            !premature.status.success(),
            "removing a read-only worktree must fail until the write bits are restored"
        );
        assert!(snapshot.exists());

        guard.release().await.expect("release the snapshot");

        assert!(!snapshot.exists(), "the snapshot directory is gone");
        let worktrees = repo.worktrees();
        assert!(
            !worktrees.contains(snapshot.to_str().expect("utf-8 path")),
            "the snapshot is no longer a registered worktree: {worktrees}"
        );
        assert!(
            worktrees.contains(repo.root().to_str().expect("utf-8 path")),
            "the main working tree is still registered: {worktrees}"
        );
        assert_eq!(
            repo.read("README.md"),
            "baseline\n",
            "the main working tree survived the teardown"
        );
    }

    #[tokio::test]
    async fn uncommitted_edits_in_the_main_tree_do_not_reach_the_snapshot() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        // A developer's in-progress edit, never committed.
        repo.write("src/lib.rs", "pub fn uncommitted() -> u8 {\n    2\n}\n");
        repo.write("notes.md", "scratch\n");
        let manager = manager(&repo);

        let guard = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("create the snapshot");

        assert_eq!(
            std::fs::read_to_string(guard.path().join("src/lib.rs")).expect("snapshot file"),
            "pub fn baseline() -> u8 {\n    1\n}\n",
            "the snapshot is cut from HEAD, not from the dirty working tree"
        );
        assert!(
            !guard.path().join("notes.md").exists(),
            "an untracked file in the main tree is not part of the snapshot"
        );

        guard.release().await.expect("release the snapshot");

        assert_eq!(
            repo.read("src/lib.rs"),
            "pub fn uncommitted() -> u8 {\n    2\n}\n",
            "the developer's uncommitted edit is intact"
        );
        assert_eq!(repo.read("notes.md"), "scratch\n");
    }

    #[tokio::test]
    async fn a_leaked_snapshot_is_reclaimed_by_the_next_round() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);

        // A snapshot whose owner died: still registered, still read-only.
        let leaked = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("create the snapshot");
        let leaked_path = leaked.path().to_path_buf();
        std::mem::forget(leaked);
        assert!(leaked_path.exists());

        let guard = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", &head, 1)
            .await
            .expect("the deterministic path is reclaimed");
        assert_eq!(guard.path(), leaked_path);
        assert!(write_bits_cleared(guard.path()));
        guard.release().await.expect("release");
        assert!(!leaked_path.exists());
    }

    #[tokio::test]
    async fn an_unknown_commit_fails_before_any_worktree_exists() {
        let repo = TempRepo::init();
        let manager = manager(&repo);

        let error = manager
            .create_readonly_snapshot("project-7", "brief-42", "explore", "0123456789abcdef", 1)
            .await
            .expect_err("an unknown commit must be refused");
        assert!(
            matches!(error, WorktreeError::UnknownCommit { .. }),
            "unexpected error: {error:?}"
        );
        assert!(!repo
            .temp_dir()
            .join("worktrees")
            .join("project-7")
            .join("brief-42-stage2-explore-r1")
            .exists());
    }

    // -- Stage 3 worktrees -------------------------------------------------

    #[tokio::test]
    async fn integration_branch_creation_is_idempotent() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let manager = manager(&repo);

        let branch = manager
            .ensure_integration_branch("b1", &base)
            .await
            .expect("create the integration branch");
        assert_eq!(branch, "panel/b1/integration");
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]),
            base
        );

        // A second Stage 3 ticket must not reset an integration pointer that already moved.
        repo.git(&["commit", "--allow-empty", "--quiet", "-m", "merged work"]);
        let moved = repo.head_sha();
        repo.git(&["branch", "-f", "panel/b1/integration", &moved]);
        manager
            .ensure_integration_branch("b1", &base)
            .await
            .expect("idempotent");
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]),
            moved
        );
    }

    #[tokio::test]
    async fn ticket_worktree_runs_on_its_own_branch_and_is_removable() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let manager = manager(&repo);
        manager
            .ensure_integration_branch("b1", &base)
            .await
            .expect("integration branch");

        let guard = manager
            .create_ticket_worktree("project-7", "b1", "T1")
            .await
            .expect("create the ticket worktree");
        assert_eq!(guard.branch(), "panel/b1/T1");
        assert_eq!(
            guard.path(),
            repo.temp_dir()
                .join("worktrees")
                .join("project-7")
                .join("b1-T1"),
            "~/.panel/worktrees/<project_id>/<brief_id>-<ticket_id>"
        );
        assert_eq!(
            std::fs::read_to_string(guard.path().join("src/lib.rs")).expect("ticket file"),
            repo.read("src/lib.rs")
        );

        // A ticket is *meant* to write, so its worktree stays writable.
        let ticket_file = guard.path().join("src/lib.rs");
        std::fs::write(&ticket_file, "pub fn ticket() -> u8 {\n    3\n}\n").expect("ticket edit");
        assert_eq!(repo.git(&["status", "--porcelain"]), "");

        let path = guard.path().to_path_buf();
        guard.release().await.expect("release the ticket worktree");
        assert!(!path.exists());
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/panel/b1/T1"]),
            base,
            "the branch survives its worktree"
        );
    }

    #[tokio::test]
    async fn a_ticket_worktree_without_a_branch_is_cut_from_the_integration_branch() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let manager = manager(&repo);

        let error = manager
            .create_ticket_worktree("project-7", "b1", "T1")
            .await
            .expect_err("no integration branch exists yet");
        assert!(
            matches!(error, WorktreeError::Git { .. }),
            "unexpected: {error:?}"
        );

        manager
            .ensure_integration_branch("b1", &base)
            .await
            .expect("integration branch");
        repo.git(&[
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "integration work",
        ]);
        let integration = repo.head_sha();
        repo.git(&["branch", "-f", "panel/b1/integration", &integration]);

        let guard = manager
            .create_ticket_worktree("project-7", "b1", "T1")
            .await
            .expect("ticket worktree");
        assert_eq!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(guard.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .expect("rev-parse"),
            integration,
            "a ticket starts from the integration branch head"
        );
        guard.release().await.expect("release");
    }

    #[tokio::test]
    async fn readonly_snapshot_mirrors_scratch_and_skips_symlinks() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let scratch_brief = repo.root().join(".scratch").join("brief-a");
        std::fs::create_dir_all(&scratch_brief).unwrap();
        std::fs::write(
            scratch_brief.join("spec.md"),
            "# Spec A\n> **Status:** In Progress\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", scratch_brief.join("escape-link")).unwrap();

        let manager = manager(&repo);
        let guard = manager
            .create_readonly_snapshot("project-7", "brief-b", "explore", &base, 1)
            .await
            .expect("snapshot");

        let mirrored = guard.path().join(".scratch/brief-a/spec.md");
        assert!(
            mirrored.is_file(),
            "in-flight .scratch spec must be readable"
        );
        assert!(std::fs::read_to_string(&mirrored)
            .unwrap()
            .contains("Spec A"));
        assert!(
            !guard.path().join(".scratch/brief-a/escape-link").exists(),
            "symlinks inside .scratch must be skipped"
        );
        assert_eq!(
            std::fs::metadata(&mirrored).unwrap().permissions().mode() & 0o222,
            0,
            "mirrored .scratch files must be read-only"
        );
        guard.release().await.expect("release");
    }

    #[tokio::test]
    async fn integration_worktree_and_surgical_cleanup_isolate_repo_root_and_sibling_briefs() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        repo.git(&["branch", "develop", &base]);
        // Keep repo_root on another branch with uncommitted changes.
        repo.git(&["checkout", "-b", "dev-local"]);
        std::fs::write(repo.root().join("dirty.txt"), "uncommitted\n").unwrap();

        let manager = manager(&repo);
        let int_a = manager
            .ensure_integration_worktree("project-7", "brief-a", "develop", None)
            .await
            .expect("integration worktree A");
        let int_b = manager
            .ensure_integration_worktree("project-7", "brief-b", "develop", None)
            .await
            .expect("integration worktree B");

        assert!(int_a.is_dir());
        assert!(int_b.is_dir());
        assert_eq!(
            repo.git(&["rev-parse", "--abbrev-ref", "HEAD"]),
            "dev-local"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join("dirty.txt")).unwrap(),
            "uncommitted\n"
        );

        // Create a child pi-worktree-* checkout and a manual developer worktree.
        let child_pi = repo
            .temp_dir()
            .join("brief-a-integration")
            .join("pi-worktree-coder-1");
        std::fs::create_dir_all(child_pi.parent().unwrap()).unwrap();
        repo.git(&[
            "worktree",
            "add",
            "--detach",
            child_pi.to_str().unwrap(),
            &base,
        ]);
        let manual_wt = repo.temp_dir().join("manual-dev-wt");
        repo.git(&[
            "worktree",
            "add",
            "--detach",
            manual_wt.to_str().unwrap(),
            &base,
        ]);

        // AbortSession cleanup (`include_integration: false`) keeps int_a while cleaning child pi-worktree-*.
        manager
            .cleanup_brief_worktrees(
                "project-7",
                "brief-a",
                std::slice::from_ref(&child_pi),
                false,
                false,
            )
            .await
            .expect("abort cleanup");
        assert!(
            int_a.is_dir(),
            "integration worktree preserved on AbortSession"
        );
        assert!(!child_pi.exists(), "child pi-worktree-* removed");
        assert!(int_b.is_dir(), "sibling brief untouched");
        assert!(manual_wt.is_dir(), "manual developer worktree untouched");

        // Full cleanup (`include_integration: true, delete_integration_branch: true`).
        manager
            .cleanup_brief_worktrees("project-7", "brief-a", &[], true, true)
            .await
            .expect("full cleanup");
        assert!(!int_a.exists());
        assert!(int_b.is_dir(), "sibling brief still untouched");
        assert!(
            manual_wt.is_dir(),
            "manual developer worktree still untouched"
        );
        assert!(!manager
            .branch_exists("refs/heads/panel/brief-a/integration")
            .await
            .unwrap());
        assert!(manager
            .branch_exists("refs/heads/panel/brief-b/integration")
            .await
            .unwrap());

        // Cleanup remaining test worktrees cleanly.
        manager
            .cleanup_brief_worktrees("project-7", "brief-b", &[], true, true)
            .await
            .expect("cleanup b");
        let _ = manager.remove_worktree(&manual_wt).await;
    }

    #[test]
    fn worktrees_wsl_warning_detects_mnt_drive() {
        let repo = TempRepo::init();
        let manager = WorktreeManager::with_worktrees_dir(repo.root(), "/mnt/d/panel-worktrees");
        let warning = manager
            .worktrees_wsl_warning()
            .expect("wsl warning on /mnt/d");
        assert_eq!(warning.drive_letter, 'd');
        assert_eq!(warning.mount_root, PathBuf::from("/mnt/d"));
    }

    #[tokio::test]
    async fn integration_worktree_and_child_pi_worktree_mount_gitignored_entries_cleanly() {
        let repo = TempRepo::init();
        std::fs::write(
            repo.root().join(".gitignore"),
            "runtime/\n.env\ntestsets/\n.scratch/\ntarget/\n.pi/\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.root().join("runtime")).unwrap();
        std::fs::write(repo.root().join("runtime/tool.sh"), "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(repo.root().join(".env"), "FOO=bar\n").unwrap();
        std::fs::create_dir_all(repo.root().join("testsets")).unwrap();
        std::fs::write(repo.root().join("testsets/case1.json"), "{}").unwrap();
        std::fs::create_dir_all(repo.root().join("target")).unwrap();
        std::fs::write(repo.root().join("target/debug"), "bin").unwrap();
        std::fs::create_dir_all(repo.root().join(".pi")).unwrap();
        std::fs::write(repo.root().join(".pi/state"), "local").unwrap();

        repo.git(&["add", ".gitignore"]);
        repo.git(&["commit", "-m", "add gitignore"]);

        let wt_dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let manager = WorktreeManager::with_worktrees_dir(repo.root(), wt_dir.path())
            .with_home_dir(Some(fake_home.path().to_path_buf()));
        let integration_wt = manager
            .ensure_integration_worktree("proj-1", "brief-1", "main", None)
            .await
            .expect("ensure integration worktree");

        for mounted in ["runtime", ".env", "testsets", ".scratch"] {
            let p = integration_wt.join(mounted);
            assert!(
                std::fs::symlink_metadata(&p)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
                "{mounted} should be a symlink in integration worktree"
            );
        }
        assert_eq!(
            std::fs::read_to_string(integration_wt.join(".env")).unwrap(),
            "FOO=bar\n"
        );
        assert!(!integration_wt.join("target").exists());
        assert!(!integration_wt.join(".pi").exists());

        let status = git(
            &integration_wt,
            manager.git_program(),
            &["status", "--porcelain"],
        )
        .await
        .unwrap();
        assert!(status.is_empty(), "expected clean status, got: {status}");

        // Simulate Stage 3 `git worktree add` creating a child `pi-worktree-test`
        let child_wt = wt_dir.path().join("proj-1").join("pi-worktree-test");
        git(
            repo.root(),
            manager.git_program(),
            &[
                "worktree",
                "add",
                "-b",
                "panel/brief-1/child-test",
                child_wt.to_str().unwrap(),
                "panel/brief-1/integration",
            ],
        )
        .await
        .expect("git worktree add child");

        for mounted in ["runtime", ".env", "testsets", ".scratch"] {
            let p = child_wt.join(mounted);
            assert!(
                std::fs::symlink_metadata(&p)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
                "{mounted} should be mounted by post-checkout in child worktree"
            );
        }
        assert!(!child_wt.join("target").exists());
        assert!(!child_wt.join(".pi").exists());
        let child_status = git(&child_wt, manager.git_program(), &["status", "--porcelain"])
            .await
            .unwrap();
        assert!(
            child_status.is_empty(),
            "expected clean child status, got: {child_status}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nested_subagent_container_cleans_up_without_symlink_bridge() {
        let repo = TempRepo::init();
        std::fs::write(repo.root().join(".gitignore"), ".env\n").unwrap();
        std::fs::write(repo.root().join(".env"), "KEY=val\n").unwrap();
        repo.git(&["add", ".gitignore"]);
        repo.git(&["commit", "-m", "gitignore"]);

        let wt_dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let mgr = WorktreeManager::with_worktrees_dir(repo.root(), wt_dir.path())
            .with_home_dir(Some(fake_home.path().to_path_buf()));

        let _int_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-sub", "main", None)
            .await
            .expect("ensure integration");

        let legacy_container = mgr.subagent_container_path("proj-1", "brief-sub").unwrap();
        let nested_container = mgr
            .nested_subagent_container_path("proj-1", "brief-sub")
            .unwrap();
        let symlink_path = mgr
            .managed_subagent_symlink_path("brief-sub")
            .unwrap()
            .unwrap();
        assert!(
            !legacy_container.exists(),
            "ensure_integration_worktree must no longer create legacy <brief>-subagents"
        );
        assert!(
            std::fs::symlink_metadata(&symlink_path).is_err(),
            "ensure_integration_worktree must no longer create ~/worktrees/<brief>-integration symlink"
        );

        // Simulate native pi-subagents nested layout under `<worktrees_dir>/<project_id>/worktrees/<brief_id>-integration/pi-worktree-*`.
        std::fs::create_dir_all(&nested_container).unwrap();
        let pi_wt_nested = nested_container.join("pi-worktree-abc");
        repo.git(&[
            "worktree",
            "add",
            "-b",
            "pi-subagents/brief-sub-abc",
            pi_wt_nested.to_str().unwrap(),
            "panel/brief-sub/integration",
        ]);
        assert!(
            std::fs::symlink_metadata(pi_wt_nested.join(".env"))
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "post-checkout must mount .env symlink inside nested worktrees/ container"
        );

        let outcome = mgr
            .cleanup_brief_worktrees("proj-1", "brief-sub", &[], true, true)
            .await
            .expect("cleanup");
        assert!(outcome.is_clean(), "expected clean outcome: {outcome:?}");
        assert!(!nested_container.exists(), "nested container removed");
        assert!(
            !wt_dir.path().join("proj-1").join(WORKTREES_DIR).exists(),
            "empty worktrees/ parent dir removed"
        );
        assert!(!mgr
            .branch_exists("refs/heads/pi-subagents/brief-sub-abc")
            .await
            .unwrap());
        assert!(!mgr
            .branch_exists("refs/heads/panel/brief-sub/integration")
            .await
            .unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_subagent_container_symlink_still_cleans_up_with_branches() {
        let repo = TempRepo::init();
        let wt_dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let mgr = WorktreeManager::with_worktrees_dir(repo.root(), wt_dir.path())
            .with_home_dir(Some(fake_home.path().to_path_buf()));

        let _int_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-legacy", "main", None)
            .await
            .expect("ensure integration");
        let container = mgr
            .ensure_subagent_container("proj-1", "brief-legacy")
            .expect("legacy container");
        let symlink_path = mgr
            .managed_subagent_symlink_path("brief-legacy")
            .unwrap()
            .unwrap();
        let pi_wt_via_symlink = symlink_path.join("pi-worktree-leg");
        repo.git(&[
            "worktree",
            "add",
            "-b",
            "pi-subagents/brief-legacy-leg",
            pi_wt_via_symlink.to_str().unwrap(),
            "panel/brief-legacy/integration",
        ]);

        let outcome = mgr
            .cleanup_brief_worktrees("proj-1", "brief-legacy", &[], true, true)
            .await
            .expect("cleanup");
        assert!(outcome.is_clean(), "expected clean outcome: {outcome:?}");
        assert!(!container.exists(), "legacy container removed");
        assert!(
            std::fs::symlink_metadata(&symlink_path).is_err(),
            "legacy managed symlink removed"
        );
        assert!(!mgr
            .branch_exists("refs/heads/pi-subagents/brief-legacy-leg")
            .await
            .unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_remove_does_not_stack_stale_suffix_on_already_stale_path() {
        assert!(is_stale_path(Path::new("/tmp/foo.stale-123")));
        assert!(!is_stale_path(Path::new("/tmp/foo-integration")));

        let repo = TempRepo::init();
        let tmp = tempfile::tempdir().unwrap();
        // Make parent dir read-only so unprivileged rename/remove of child fails.
        let parent = tmp.path().join("ro-parent");
        let stale_dir = parent.join("brief-x-integration.stale-123");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(stale_dir.join("file.txt"), "data").unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();

        let err = force_remove_git_worktree(repo.root(), Path::new("git"), &stale_dir)
            .await
            .expect_err("should fail to remove inside read-only parent");
        // Restore parent permissions before any assertions so TempDir drops cleanly.
        let _ = std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755));

        assert_eq!(
            err.0, stale_dir,
            "already-stale path must not gain another .stale-* suffix"
        );
        assert!(
            stale_dir.exists(),
            "original stale dir remains at same path without stacking"
        );
        assert!(
            err.1.contains(&stale_dir.display().to_string()),
            "failure reason must include exact path: {}",
            err.1
        );
        let siblings: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            siblings,
            vec!["brief-x-integration.stale-123"],
            "no extra .stale-*.stale-* sibling created"
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_owner_uid_mismatch_reports_first_differing_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("a.txt");
        std::fs::write(&file, "x").unwrap();

        let my_uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").unwrap());
        assert_eq!(first_owner_uid_mismatch_against(tmp.path(), my_uid), None);
        let found = first_owner_uid_mismatch_against(tmp.path(), my_uid.wrapping_add(1))
            .expect("mismatch expected when expected_uid differs");
        assert_eq!(found.0, my_uid.wrapping_add(1));
        assert_eq!(found.1, my_uid);
        assert_eq!(found.2, tmp.path());
    }

    #[tokio::test]
    async fn ensure_integration_worktree_evicts_foreign_checkout_and_reuses_healthy() {
        let repo = TempRepo::init();
        let wt_dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let foreign_dir = tempfile::tempdir().unwrap();
        let mgr = WorktreeManager::with_worktrees_dir(repo.root(), wt_dir.path())
            .with_home_dir(Some(fake_home.path().to_path_buf()));

        let foreign_wt = foreign_dir.path().join("old-checkout");
        repo.git(&[
            "worktree",
            "add",
            "-b",
            "panel/brief-evict/integration",
            foreign_wt.to_str().unwrap(),
            "HEAD",
        ]);
        assert!(foreign_wt.is_dir());

        let int_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-evict", "main", None)
            .await
            .expect("evict foreign and create target");
        assert!(!foreign_wt.exists(), "foreign worktree evicted");
        assert!(int_wt.is_dir(), "target worktree created");

        // Re-running on a healthy matching worktree reuses it in place (untracked marker preserved).
        std::fs::write(int_wt.join("marker.txt"), "keep").unwrap();
        let reused = mgr
            .ensure_integration_worktree("proj-1", "brief-evict", "main", None)
            .await
            .expect("reuse healthy");
        assert_eq!(reused, int_wt);
        assert_eq!(
            std::fs::read_to_string(reused.join("marker.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forced_cleanup_handles_locked_and_readonly_trees_and_validates_retry_bounds() {
        let repo = TempRepo::init();
        let wt_dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let mgr = WorktreeManager::with_worktrees_dir(repo.root(), wt_dir.path())
            .with_home_dir(Some(fake_home.path().to_path_buf()));

        let int_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-lock", "main", None)
            .await
            .expect("ensure integration");
        // Lock the worktree AND make a subdirectory read-only.
        repo.git(&["worktree", "lock", int_wt.to_str().unwrap()]);
        let ro_dir = int_wt.join("readonly-sub");
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::write(ro_dir.join("file.txt"), "locked").unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let outcome = mgr
            .cleanup_brief_worktrees("proj-1", "brief-lock", &[], true, true)
            .await
            .expect("cleanup locked + readonly");
        assert!(
            outcome.is_clean(),
            "double --force + tolerant chmod should remove locked readonly tree: {outcome:?}"
        );
        assert!(!int_wt.exists());

        // Retry path bounds validation rejects escapes outside project worktrees root.
        assert!(!mgr.validate_retry_cleanup_path(
            "proj-1",
            Some("brief-lock"),
            Path::new("/etc/passwd")
        ));
        assert!(!mgr.validate_retry_cleanup_path(
            "proj-1",
            Some("brief-lock"),
            &wt_dir.path().join("proj-1/../other-proj/foo")
        ));
        assert!(!mgr.validate_retry_cleanup_path(
            "proj-1",
            Some("brief-lock"),
            &wt_dir.path().join("proj-1")
        ));
        assert!(mgr.validate_retry_cleanup_path(
            "proj-1",
            Some("brief-lock"),
            &wt_dir
                .path()
                .join("proj-1/brief-lock-integration.stale-123")
        ));
        assert!(mgr.validate_retry_cleanup_path(
            "proj-1",
            Some("brief-lock"),
            &fake_home.path().join("worktrees/brief-lock-integration")
        ));
    }

    #[tokio::test]
    async fn reconcile_sweep_orphans_cleans_unretained_and_preserves_retained_and_unmanaged() {
        let repo = TempRepo::init();
        let wt_dir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let mgr = WorktreeManager::with_worktrees_dir(repo.root(), wt_dir.path())
            .with_home_dir(Some(fake_home.path().to_path_buf()));

        let retained_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-keep", "main", None)
            .await
            .unwrap();
        let orphan_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-orphan", "main", None)
            .await
            .unwrap();
        let active_wt = mgr
            .ensure_integration_worktree("proj-1", "brief-active", "main", None)
            .await
            .unwrap();

        // Create a `.stale-*` dir, nested `worktrees/<brief_id>-integration`, empty legacy
        // `~/worktrees/<brief_id>-integration`, non-empty unknown `~/worktrees/brief-nonempty-integration`,
        // an unmanaged `~/worktrees/<repo_name>/pi-worktree-manual`, and a dangling `pi-subagents/*` branch.
        let stale_dir = wt_dir.path().join("proj-1/brief-old-integration.stale-999");
        std::fs::create_dir_all(&stale_dir).unwrap();
        let nested_orphan = mgr
            .nested_subagent_container_path("proj-1", "brief-nested-orphan")
            .unwrap();
        std::fs::create_dir_all(&nested_orphan).unwrap();
        let nested_retained = mgr
            .nested_subagent_container_path("proj-1", "brief-keep")
            .unwrap();
        std::fs::create_dir_all(&nested_retained).unwrap();
        let nested_active = mgr
            .nested_subagent_container_path("proj-1", "brief-active")
            .unwrap();
        std::fs::create_dir_all(&nested_active).unwrap();
        let legacy_empty_dir = fake_home.path().join("worktrees/brief-empty-integration");
        std::fs::create_dir_all(&legacy_empty_dir).unwrap();
        let legacy_nonempty_dir = fake_home
            .path()
            .join("worktrees/brief-nonempty-integration");
        std::fs::create_dir_all(&legacy_nonempty_dir).unwrap();
        std::fs::write(legacy_nonempty_dir.join("keep.txt"), "do not delete").unwrap();
        let repo_name = repo.root().file_name().unwrap().to_str().unwrap();
        let unmanaged_pi = fake_home
            .path()
            .join("worktrees")
            .join(repo_name)
            .join("pi-worktree-manual");
        std::fs::create_dir_all(&unmanaged_pi).unwrap();
        repo.git(&["branch", "pi-subagents/dangling-reconcile", "HEAD"]);

        let retained = std::collections::BTreeSet::from(["brief-keep".to_string()]);
        let active = std::collections::BTreeSet::from(["brief-active".to_string()]);
        let outcome = mgr
            .reconcile_sweep_orphans("proj-1", &retained, &active)
            .await;
        assert!(
            outcome.failed_paths.is_empty(),
            "unexpected path failures: {outcome:?}"
        );
        assert!(
            outcome
                .failed_branches
                .iter()
                .any(|(b, reason)| b == "pi-subagents/dangling-reconcile"
                    && reason.contains("manual Retry Cleanup")),
            "dangling pi-subagents/* branch must be surfaced for confirmation: {outcome:?}"
        );
        assert!(
            mgr.branch_exists("refs/heads/pi-subagents/dangling-reconcile")
                .await
                .unwrap(),
            "dangling pi-subagents/* branch must NOT be silently deleted"
        );
        assert!(retained_wt.is_dir(), "retained brief preserved");
        assert!(active_wt.is_dir(), "active brief preserved");
        assert!(!orphan_wt.exists(), "orphan brief swept");
        assert!(!stale_dir.exists(), "stale dir swept");
        assert!(!nested_orphan.exists(), "nested orphan container swept");
        assert!(
            nested_retained.is_dir(),
            "retained nested container preserved"
        );
        assert!(nested_active.is_dir(), "active nested container preserved");
        assert!(
            wt_dir.path().join("proj-1").join(WORKTREES_DIR).is_dir(),
            "non-empty worktrees/ parent dir preserved while active/retained containers remain"
        );
        assert!(
            !legacy_empty_dir.exists(),
            "legacy empty ~/worktrees/<brief>-integration dir removed"
        );
        assert!(
            legacy_nonempty_dir.is_dir(),
            "legacy non-empty plain dir MUST NOT be auto-deleted"
        );
        assert!(
            unmanaged_pi.is_dir(),
            "unmanaged ~/worktrees/<repo>/pi-worktree-* MUST NEVER be auto-deleted"
        );
    }
}
