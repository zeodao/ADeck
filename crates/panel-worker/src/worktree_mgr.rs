//! Git worktree lifecycle: the WSL `/mnt/*` guard, Stage 2 read-only snapshots, and Stage 3
//! ticket worktrees.
//!
//! `GLOSSARY.md` §4 defines the **Read-Only Snapshot Worktree** (`Stage2ReadOnlyWorktree`) as a
//! detached, `chmod -R a-w` checkout at `~/.panel/worktrees/<project_id>/stage2-ro-r<round>`. It
//! exists so Stage 2 exploration never races with the developer's own dirty working tree: the
//! snapshot is cut from a committed `head_commit_sha`, so an uncommitted edit in the main checkout
//! cannot leak into (or be damaged by) an exploration round.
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

use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

use crate::panel_home_dir;

/// The directory under `~/.panel` that holds every worktree the daemon manages.
pub const WORKTREES_DIR: &str = "worktrees";

/// The directory-name prefix of a Stage 2 read-only snapshot, suffixed with `r<round>`.
pub const SNAPSHOT_DIR_PREFIX: &str = "stage2-ro-r";

/// The first path segment of every branch the daemon owns (`panel/<brief_id>/…`).
pub const PANEL_BRANCH_PREFIX: &str = "panel";

/// The branch suffix of a requirement's integration branch (`panel/<brief_id>/integration`).
pub const INTEGRATION_BRANCH_NAME: &str = "integration";

/// The machine-readable code carried by a [`WslMountWarning`].
pub const WSL_MNT_WARNING_CODE: &str = "wsl_mnt_9p_path";

/// The write bits `chmod -R a-w` clears, and `chmod -R u+w` restores the owner bit of.
const WRITE_BITS: u32 = 0o222;
const OWNER_WRITE_BIT: u32 = 0o200;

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
    /// A project/ticket identifier cannot be used as a path segment or branch segment.
    #[error("`{field}` value {value:?} is not a usable identifier")]
    InvalidIdentifier {
        /// Which identifier was rejected, e.g. `project_id`.
        field: &'static str,
        /// The rejected value.
        value: String,
    },
    /// A command the worktree depends on was called with an impossible value.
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
    let mount_root = wsl_mount_root(repo_root)?;
    let drive_letter = mount_root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.chars().next())
        .expect("a detected mount root always ends in one drive letter");
    let wsl_kernel = read_proc_version().is_some_and(|version| is_wsl_kernel(&version));

    Some(WslMountWarning {
        code: WSL_MNT_WARNING_CODE,
        repo_path: repo_root.to_path_buf(),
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

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

/// Apply `chmod -R <transform>` to `root`, without following symlinks out of the tree.
///
/// Symlinks are rewritten as links, never as their targets: a snapshot may contain a tracked
/// symlink pointing outside the worktree, and `chmod -R` (like this) must not follow it.
fn set_tree_mode(root: &Path, transform: fn(u32) -> u32) -> Result<(), WorktreeError> {
    let metadata = std::fs::symlink_metadata(root).map_err(|source| WorktreeError::io(root, source))?;
    let mode = metadata.permissions().mode();
    let transformed = transform(mode);
    if transformed != mode {
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(transformed))
            .map_err(|source| WorktreeError::io(root, source))?;
    }
    if !metadata.is_dir() {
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
        Err(WorktreeError::InvalidIdentifier {
            field,
            value: value.to_string(),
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

/// The blocking twin of [`git`], for `Drop`, where awaiting is impossible.
fn git_blocking(repo_root: &Path, git_program: &Path, args: &[&str]) -> std::io::Result<()> {
    let status = std::process::Command::new(git_program)
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "git {} exited with {status}",
            args.join(" ")
        )))
    }
}

fn path_arg(path: &Path) -> Result<&str, WorktreeError> {
    path.to_str()
        .ok_or_else(|| WorktreeError::InvalidArgument {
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
    git_program: PathBuf,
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
        Ok(Self::with_worktrees_dir(
            repo_root,
            panel_home.join(WORKTREES_DIR),
        ))
    }

    /// A manager with an explicit worktree root, which is how tests keep `$HOME` untouched.
    pub fn with_worktrees_dir(repo_root: impl Into<PathBuf>, worktrees_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            worktrees_dir: worktrees_dir.into(),
            // `git` is resolved through `PATH` on purpose: unlike the agent binary, Git is a
            // host-level tool the daemon does not ship or pin.
            git_program: PathBuf::from("git"),
        }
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

    /// `~/.panel/worktrees/<project_id>/stage2-ro-r<round>`.
    pub fn snapshot_path(&self, project_id: &str, round: u32) -> Result<PathBuf, WorktreeError> {
        validate_identifier("project_id", project_id)?;
        validate_round(round)?;
        Ok(self
            .worktrees_dir
            .join(project_id)
            .join(format!("{SNAPSHOT_DIR_PREFIX}{round}")))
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

    /// `<worktrees_dir>/<brief_id>/<ticket_id>`.
    pub fn ticket_worktree_path(
        &self,
        brief_id: &str,
        ticket_id: &str,
    ) -> Result<PathBuf, WorktreeError> {
        validate_identifier("brief_id", brief_id)?;
        validate_identifier("ticket_id", ticket_id)?;
        Ok(self.worktrees_dir.join(brief_id).join(ticket_id))
    }

    /// The WSL `/mnt/[a-z]` performance/locking warning for the bound repository, if it applies.
    pub fn wsl_warning(&self) -> Option<WslMountWarning> {
        detect_wsl_mnt_path(&self.repo_root)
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
        git(&self.repo_root, &self.git_program, &["branch", &branch, base_sha]).await?;
        Ok(branch)
    }

    /// Create a detached read-only snapshot worktree at `head_commit_sha` for one Stage 2 round.
    ///
    /// The returned guard owns the snapshot: it is the only thing that can restore the write bits
    /// and remove the worktree, and its `Drop` reclaims a leaked snapshot so a crashed round cannot
    /// leave `/mnt`-style lock contention or a stale read-only tree behind.
    pub async fn create_readonly_snapshot(
        &self,
        project_id: &str,
        head_commit_sha: &str,
        round: u32,
    ) -> Result<ReadOnlyWorktreeGuard, WorktreeError> {
        let path = self.snapshot_path(project_id, round)?;
        self.resolve_commit(head_commit_sha).await?;
        self.prepare_worktree_dir(&path).await?;
        let path_str = path_arg(&path)?;
        git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "add", "--detach", path_str, head_commit_sha],
        )
        .await?;

        let guard = ReadOnlyWorktreeGuard {
            repo_root: self.repo_root.clone(),
            git_program: self.git_program.clone(),
            path: path.clone(),
            project_id: project_id.to_string(),
            round,
            head_commit_sha: head_commit_sha.to_string(),
            released: false,
        };
        if let Err(error) = make_tree_read_only(&path) {
            // A half-locked tree is worse than no tree: undo the checkout before reporting.
            let _ = git(
                &self.repo_root,
                &self.git_program,
                &["worktree", "remove", "--force", path_str],
            )
            .await;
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
        brief_id: &str,
        ticket_id: &str,
    ) -> Result<TicketWorktreeGuard, WorktreeError> {
        let branch = self.ticket_branch(brief_id, ticket_id)?;
        let path = self.ticket_worktree_path(brief_id, ticket_id)?;
        self.prepare_worktree_dir(&path).await?;
        let path_str = path_arg(&path)?;
        if self.branch_exists(&format!("refs/heads/{branch}")).await? {
            git(&self.repo_root, &self.git_program, &["worktree", "add", path_str, &branch])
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
            repo_root: self.repo_root.clone(),
            git_program: self.git_program.clone(),
            path,
            branch,
            released: false,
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
            std::fs::create_dir_all(parent)
                .map_err(|source| WorktreeError::io(parent, source))?;
        }
        if !path.exists() {
            return Ok(());
        }
        // A queued round reuses the deterministic path, so a snapshot whose owner died (panicked
        // task, killed daemon) must be reclaimed rather than block every later round.
        let _ = restore_tree_write_permissions(path);
        let path_str = path_arg(path)?;
        let removed = git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "remove", "--force", path_str],
        )
        .await
        .is_ok();
        if !removed {
            std::fs::remove_dir_all(path).map_err(|source| WorktreeError::io(path, source))?;
            let _ = git(&self.repo_root, &self.git_program, &["worktree", "prune"]).await;
        }
        if path.exists() {
            return Err(WorktreeError::Io {
                path: path.to_path_buf(),
                source: std::io::Error::other("a stale worktree could not be reclaimed"),
            });
        }
        Ok(())
    }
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
/// (`chmod -R u+w` *then* `git worktree remove --force`), and `Drop` is the safety net for a
/// caller that returns early or panics.
#[derive(Debug)]
pub struct ReadOnlyWorktreeGuard {
    repo_root: PathBuf,
    git_program: PathBuf,
    path: PathBuf,
    project_id: String,
    round: u32,
    head_commit_sha: String,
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
    pub async fn release(mut self) -> Result<(), WorktreeError> {
        self.released = true;
        if !self.path.exists() {
            return Ok(());
        }
        restore_tree_write_permissions(&self.path)?;
        let path_str = path_arg(&self.path)?;
        let git_error = match git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "remove", "--force", path_str],
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        // A previous `git worktree remove` that failed halfway leaves Git with no registration
        // but the directory still on disk. The directory is inside our own worktree root, so
        // deleting it and pruning the stale registration is the recovery, not a refactor.
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => {
                let _ = git(&self.repo_root, &self.git_program, &["worktree", "prune"]).await;
                Ok(())
            }
            Err(_) => Err(git_error),
        }
    }
}

impl Drop for ReadOnlyWorktreeGuard {
    fn drop(&mut self) {
        if self.released || !self.path.exists() {
            return;
        }
        // Best effort only, and blocking on purpose: a leaked read-only worktree is exactly what
        // breaks the next round's `git worktree add` on the same deterministic path.
        let _ = restore_tree_write_permissions(&self.path);
        if let Ok(path) = path_arg(&self.path) {
            let _ = git_blocking(
                &self.repo_root,
                &self.git_program,
                &["worktree", "remove", "--force", path],
            );
        }
    }
}

/// A live Stage 3 ticket worktree on `panel/<brief_id>/<ticket_id>`.
#[derive(Debug)]
pub struct TicketWorktreeGuard {
    repo_root: PathBuf,
    git_program: PathBuf,
    path: PathBuf,
    branch: String,
    released: bool,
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
    pub async fn release(mut self) -> Result<(), WorktreeError> {
        self.released = true;
        if !self.path.exists() {
            return Ok(());
        }
        let path_str = path_arg(&self.path)?;
        git(
            &self.repo_root,
            &self.git_program,
            &["worktree", "remove", "--force", path_str],
        )
        .await?;
        Ok(())
    }
}

impl Drop for TicketWorktreeGuard {
    fn drop(&mut self) {
        if self.released || !self.path.exists() {
            return;
        }
        if let Ok(path) = path_arg(&self.path) {
            let _ = git_blocking(
                &self.repo_root,
                &self.git_program,
                &["worktree", "remove", "--force", path],
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A real temporary Git repository, so worktree behaviour is exercised against real Git.
    pub(crate) struct TempRepo {
        dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl TempRepo {
        /// `git init` plus one commit containing `src/lib.rs` and `README.md`.
        pub(crate) fn init() -> Self {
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
        pub(crate) fn root(&self) -> &Path {
            &self.root
        }

        /// The temp directory that holds the repository, for worktree roots outside the checkout.
        pub(crate) fn temp_dir(&self) -> &Path {
            self.dir.path()
        }

        pub(crate) fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(&path, contents).expect("write fixture file");
        }

        pub(crate) fn read(&self, relative: &str) -> String {
            std::fs::read_to_string(self.root.join(relative)).expect("read fixture file")
        }

        pub(crate) fn commit_all(&self, message: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "--quiet", "-m", message]);
            self.head_sha()
        }

        pub(crate) fn head_sha(&self) -> String {
            self.git(&["rev-parse", "HEAD"])
        }

        /// Run a `git` command in the repository and panic on failure, returning trimmed stdout.
        pub(crate) fn git(&self, args: &[&str]) -> String {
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
        pub(crate) fn worktrees(&self) -> String {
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
        assert_eq!(
            warning.repo_path,
            PathBuf::from("/mnt/c/Users/alice/repo")
        );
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
        assert_eq!(warning.wsl_kernel, is_wsl_kernel(&read_proc_version().unwrap_or_default()));

        // The daemon logs it, so it has to survive JSON encoding as a structured event.
        let json = serde_json::to_value(&warning).expect("warning serializes");
        assert_eq!(json["code"], WSL_MNT_WARNING_CODE);
        assert_eq!(json["drive_letter"], "c");
        assert_eq!(json["mount_root"], "/mnt/c");

        assert_eq!(detect_wsl_mnt_path(Path::new("/home/alice/src/repo")), None);

        // The daemon's entry point is the manager, which reports the guard for its bound repo.
        let bound = WorktreeManager::with_worktrees_dir("/mnt/c/Users/alice/repo", "/tmp/worktrees");
        assert_eq!(bound.wsl_warning().map(|warning| warning.mount_root), Some(PathBuf::from("/mnt/c")));
        let native = WorktreeManager::with_worktrees_dir("/home/alice/src/repo", "/tmp/worktrees");
        assert_eq!(native.wsl_warning(), None);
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
            manager.snapshot_path("project-7", 2).expect("snapshot path"),
            panel_home
                .join("worktrees")
                .join("project-7")
                .join("stage2-ro-r2"),
            "the snapshot is ~/.panel/worktrees/<project_id>/stage2-ro-r<round>"
        );
        assert_eq!(
            manager.ticket_branch("b1", "T1").expect("branch"),
            "panel/b1/T1"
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
                    manager.snapshot_path(project_id, 1),
                    Err(WorktreeError::InvalidIdentifier { .. })
                ),
                "project_id {project_id:?} must be rejected"
            );
        }
        assert!(matches!(
            manager.snapshot_path("project-7", 0),
            Err(WorktreeError::InvalidArgument { field: "round", .. })
        ));
        assert!(matches!(
            manager.ticket_worktree_path("b1", "../../etc"),
            Err(WorktreeError::InvalidIdentifier { .. })
        ));
    }

    #[tokio::test]
    async fn create_readonly_snapshot_checks_out_a_detached_read_only_tree() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);

        let guard = manager
            .create_readonly_snapshot("project-7", &head, 2)
            .await
            .expect("create the snapshot");

        assert_eq!(
            guard.path(),
            repo.temp_dir()
                .join("worktrees")
                .join("project-7")
                .join("stage2-ro-r2")
        );
        assert_eq!(guard.head_commit_sha(), head);
        assert_eq!(guard.round(), 2);
        assert_eq!(guard.project_id(), "project-7");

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
            create.expect_err("creating a file in a read-only snapshot must fail").kind(),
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
    async fn release_restores_write_bits_before_removing_the_worktree() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);
        let guard = manager
            .create_readonly_snapshot("project-7", &head, 1)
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
            .create_readonly_snapshot("project-7", &head, 1)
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
            .create_readonly_snapshot("project-7", &head, 1)
            .await
            .expect("create the snapshot");
        let leaked_path = leaked.path().to_path_buf();
        std::mem::forget(leaked);
        assert!(leaked_path.exists());

        let guard = manager
            .create_readonly_snapshot("project-7", &head, 1)
            .await
            .expect("the deterministic path is reclaimed");
        assert_eq!(guard.path(), leaked_path);
        assert!(write_bits_cleared(guard.path()));
        guard.release().await.expect("release");
        assert!(!leaked_path.exists());
    }

    #[tokio::test]
    async fn dropping_an_unreleased_guard_removes_the_snapshot() {
        let repo = TempRepo::init();
        let head = repo.head_sha();
        let manager = manager(&repo);
        let path = {
            let guard = manager
                .create_readonly_snapshot("project-7", &head, 1)
                .await
                .expect("create the snapshot");
            guard.path().to_path_buf()
        };

        assert!(!path.exists(), "Drop restores write bits and removes the tree");
        assert!(!repo.worktrees().contains(path.to_str().expect("utf-8 path")));
    }

    #[tokio::test]
    async fn an_unknown_commit_fails_before_any_worktree_exists() {
        let repo = TempRepo::init();
        let manager = manager(&repo);

        let error = manager
            .create_readonly_snapshot("project-7", "0123456789abcdef", 1)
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
            .join("stage2-ro-r1")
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
            .create_ticket_worktree("b1", "T1")
            .await
            .expect("create the ticket worktree");
        assert_eq!(guard.branch(), "panel/b1/T1");
        assert_eq!(
            guard.path(),
            repo.temp_dir().join("worktrees").join("b1").join("T1")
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
            .create_ticket_worktree("b1", "T1")
            .await
            .expect_err("no integration branch exists yet");
        assert!(matches!(error, WorktreeError::Git { .. }), "unexpected: {error:?}");

        manager
            .ensure_integration_branch("b1", &base)
            .await
            .expect("integration branch");
        repo.git(&["commit", "--allow-empty", "--quiet", "-m", "integration work"]);
        let integration = repo.head_sha();
        repo.git(&["branch", "-f", "panel/b1/integration", &integration]);

        let guard = manager
            .create_ticket_worktree("b1", "T1")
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
}
