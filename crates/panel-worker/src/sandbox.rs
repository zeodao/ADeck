//! Unified Linux `Landlock` managed sandbox (`ADR-0022`).
//!
//! Enforces a single OS-level filesystem write boundary on every child process tree spawned by
//! `panel-worker` (`ManagedAgentSession` runs and `global_acceptance_cmds`):
//!
//! * **Read-anywhere:** `/` is granted read + execute access so agents can inspect sibling
//!   reference directories and `<repo_root>` source files without path masking or network
//!   isolation.
//! * **Write-allowlist:** Only explicit per-requirement directories (worktrees,
//!   `<repo_root>/.git`, `<repo_root>/.scratch/<brief_id>`, `/tmp`, `~/.pi`, toolchain caches, and
//!   configured `extra_writable_paths`) are writable; writes anywhere else fail with `EACCES`.
//!
//! Uses pure-safe Rust (`landlock` crate + `std::os::unix::process::CommandExt::exec`) and obeys
//! `#![forbid(unsafe_code)]`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Hidden `panel-worker` subcommand used to self-re-exec into a Landlock-restricted child.
pub const SANDBOX_EXEC_SUBCOMMAND: &str = "__sandbox-exec";

/// Sandbox enforcement mode (`worker.toml` `[sandbox].mode` / `PANEL_SANDBOX_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Enforce Landlock when supported by the kernel; degrade with a warning otherwise.
    #[default]
    Auto,
    /// Require Landlock; fail closed if the kernel does not support it.
    Required,
    /// Disable Landlock wrapping and run commands directly.
    Off,
}

impl fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Required => f.write_str("required"),
            Self::Off => f.write_str("off"),
        }
    }
}

impl FromStr for SandboxMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "required" => Ok(Self::Required),
            "off" => Ok(Self::Off),
            other => Err(format!(
                "invalid sandbox mode `{other}`; expected `auto`, `required`, or `off`"
            )),
        }
    }
}

/// Result of probing the host kernel for Landlock support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProbeStatus {
    /// Whether Landlock rulesets can be created on this host.
    pub supported: bool,
    /// Human-readable status detail.
    pub detail: String,
}

impl SandboxProbeStatus {
    /// Probe the current host for Landlock support without restricting this process.
    pub fn probe() -> Self {
        #[cfg(target_os = "linux")]
        {
            use landlock::{Access, AccessFs, Ruleset, RulesetAttr, ABI};
            let abi = ABI::V5;
            match Ruleset::default()
                .handle_access(AccessFs::from_all(abi))
                .and_then(|r| r.create())
            {
                Ok(_) => Self {
                    supported: true,
                    detail: "linux landlock ruleset supported".to_string(),
                },
                Err(err) => Self {
                    supported: false,
                    detail: format!("linux landlock unavailable: {err}"),
                },
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                supported: false,
                detail: "landlock is only supported on Linux".to_string(),
            }
        }
    }
}

/// Errors returned while constructing or entering a [`ManagedSandboxSpec`].
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// `SandboxMode::Required` was requested, but Landlock is unavailable on this host.
    #[error("managed sandbox is required but unavailable: {0}")]
    Unavailable(String),
    /// Invalid arguments passed to `__sandbox-exec`.
    #[error("invalid sandbox-exec arguments: {0}")]
    InvalidArgs(String),
    /// Filesystem or `exec` I/O error.
    #[error("sandbox I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// Landlock ruleset construction or enforcement failed.
    #[error("landlock enforcement failed: {0}")]
    Ruleset(String),
}

/// Specification for one sandboxed child process tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSandboxSpec {
    /// Enforcement policy (`auto`, `required`, `off`).
    pub mode: SandboxMode,
    /// Path to the `panel-worker` executable used for `__sandbox-exec` self-re-entry.
    pub worker_binary: PathBuf,
    /// Canonical or configured repository root (`<REPO_ROOT>`).
    pub repo_root: PathBuf,
    /// Root directory for Worker-managed worktrees (`~/.panel/worktrees`).
    pub worktrees_dir: PathBuf,
    /// Owning project identifier.
    pub project_id: String,
    /// Active requirement brief identifier, if scoped to one requirement.
    pub brief_id: Option<String>,
    /// Override for `$HOME` (used for hermetic tests and `~/` expansion).
    pub home_dir: Option<PathBuf>,
    /// Active worktree root whose top-level symlinks should be allowlisted.
    pub worktree_path: Option<PathBuf>,
    /// Additional writable paths configured in `worker.toml` / env.
    pub extra_writable_paths: Vec<PathBuf>,
}

impl ManagedSandboxSpec {
    /// Build a spec using `std::env::current_exe()` for `worker_binary` when available.
    pub fn new(
        mode: SandboxMode,
        repo_root: PathBuf,
        worktrees_dir: PathBuf,
        project_id: impl Into<String>,
        brief_id: Option<String>,
    ) -> Self {
        let worker_binary =
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("panel-worker"));
        Self {
            mode,
            worker_binary,
            repo_root,
            worktrees_dir,
            project_id: project_id.into(),
            brief_id,
            home_dir: std::env::var_os("HOME").map(PathBuf::from),
            worktree_path: None,
            extra_writable_paths: Vec::new(),
        }
    }

    /// Attach the active worktree path so top-level mounted symlinks are writable.
    pub fn with_worktree_path(mut self, worktree_path: impl Into<PathBuf>) -> Self {
        self.worktree_path = Some(worktree_path.into());
        self
    }

    /// Resolve and materialize the allowlist of writable paths for this spec.
    pub fn resolve_writable_paths(&self) -> Result<Vec<PathBuf>, SandboxError> {
        let mut paths = BTreeSet::new();
        let home = self
            .home_dir
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from));

        // 1. Worktrees for this project & brief.
        let project_worktrees = self.worktrees_dir.join(&self.project_id);
        fs::create_dir_all(&project_worktrees)?;
        insert_canonical(&mut paths, &project_worktrees);

        if let (Some(home_dir), Some(brief_id)) = (&home, &self.brief_id) {
            let home_worktrees = home_dir.join("worktrees");
            if home_worktrees.exists() {
                insert_canonical(&mut paths, &home_worktrees);
            }
            let integration_wt = home_worktrees.join(format!("{brief_id}-integration"));
            if integration_wt.exists() {
                insert_canonical(&mut paths, &integration_wt);
            }
        }

        // 1b. Top-level symlinks mounted into the active worktree (ADR-0020 / ADR-0022).
        if let Some(wt) = &self.worktree_path {
            if wt.is_dir() {
                for entry in fs::read_dir(wt)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    if name == OsStr::new(".git") || name == OsStr::new(".pi") {
                        continue;
                    }
                    if !entry.file_type()?.is_symlink() {
                        continue;
                    }
                    let target = fs::read_link(entry.path())?;
                    let resolved = if target.is_relative() {
                        wt.join(target)
                    } else {
                        target
                    };
                    if resolved.exists() {
                        insert_canonical(&mut paths, &resolved);
                    }
                }
            }
        }

        // 2. `<repo_root>/.git` and `<repo_root>/.scratch/<brief_id>`.
        let git_dir = self.repo_root.join(".git");
        if git_dir.exists() {
            insert_canonical(&mut paths, &git_dir);
        }
        let scratch_dir = match &self.brief_id {
            Some(brief_id) => self.repo_root.join(".scratch").join(brief_id),
            None => self.repo_root.join(".scratch"),
        };
        if self.repo_root.exists() {
            fs::create_dir_all(&scratch_dir)?;
            insert_canonical(&mut paths, &scratch_dir);
        }

        // 3. Standard temp/device nodes & user toolchain/agent caches.
        for system_path in [
            "/tmp",
            "/var/tmp",
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/urandom",
            "/dev/tty",
            "/dev/pts",
        ] {
            let p = Path::new(system_path);
            if p.exists() {
                paths.insert(p.to_path_buf());
            }
        }

        if let Some(home_dir) = &home {
            let pi_dir = home_dir.join(".pi");
            if fs::create_dir_all(&pi_dir).is_ok() || pi_dir.exists() {
                insert_canonical(&mut paths, &pi_dir);
            }

            for rel in [".cargo", ".rustup", ".cache", ".local/share/pnpm", ".npm"] {
                let candidate = home_dir.join(rel);
                if candidate.exists() {
                    insert_canonical(&mut paths, &candidate);
                }
            }
        }

        // 4. Extra configured writable paths (with `~/` expansion).
        for raw in &self.extra_writable_paths {
            let expanded = expand_tilde(raw, home.as_deref());
            if expanded.exists() {
                insert_canonical(&mut paths, &expanded);
            } else {
                paths.insert(expanded);
            }
        }

        Ok(paths.into_iter().collect())
    }
}

fn insert_canonical(set: &mut BTreeSet<PathBuf>, path: &Path) {
    match fs::canonicalize(path) {
        Ok(canon) => {
            set.insert(canon);
        }
        Err(_) => {
            set.insert(path.to_path_buf());
        }
    }
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    let s = path.to_string_lossy();
    if s == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Wrap `(program, args)` with `panel-worker __sandbox-exec` when `spec` enables Landlock.
pub fn wrap_command(
    spec: Option<&ManagedSandboxSpec>,
    program: &OsStr,
    args: &[OsString],
) -> Result<(OsString, Vec<OsString>), SandboxError> {
    let Some(spec) = spec else {
        return Ok((program.to_os_string(), args.to_vec()));
    };
    if spec.mode == SandboxMode::Off {
        return Ok((program.to_os_string(), args.to_vec()));
    }
    let probe = SandboxProbeStatus::probe();
    wrap_command_with_probe(Some(spec), program, args, &probe)
}

/// Testable variant of [`wrap_command`] accepting an explicit [`SandboxProbeStatus`].
pub fn wrap_command_with_probe(
    spec: Option<&ManagedSandboxSpec>,
    program: &OsStr,
    args: &[OsString],
    probe: &SandboxProbeStatus,
) -> Result<(OsString, Vec<OsString>), SandboxError> {
    let Some(spec) = spec else {
        return Ok((program.to_os_string(), args.to_vec()));
    };
    if spec.mode == SandboxMode::Off {
        return Ok((program.to_os_string(), args.to_vec()));
    }
    if !probe.supported {
        return match spec.mode {
            SandboxMode::Required => Err(SandboxError::Unavailable(probe.detail.clone())),
            SandboxMode::Auto => {
                eprintln!(
                    "panel-worker: sandbox mode=auto degrading without Landlock: {}",
                    probe.detail
                );
                Ok((program.to_os_string(), args.to_vec()))
            }
            SandboxMode::Off => Ok((program.to_os_string(), args.to_vec())),
        };
    }

    let rw_paths = spec.resolve_writable_paths()?;
    let mut wrapped_args = Vec::with_capacity(rw_paths.len() * 2 + args.len() + 3);
    wrapped_args.push(OsString::from(SANDBOX_EXEC_SUBCOMMAND));
    for path in rw_paths {
        wrapped_args.push(OsString::from("--rw"));
        wrapped_args.push(path.into_os_string());
    }
    wrapped_args.push(OsString::from("--"));
    wrapped_args.push(program.to_os_string());
    wrapped_args.extend(args.iter().cloned());

    Ok((spec.worker_binary.as_os_str().to_os_string(), wrapped_args))
}

/// Parse `--rw <dir> ... -- <program> <args...>`, apply Landlock to the current process,
/// and `exec` `<program> <args...>`.
pub fn run_sandbox_exec_from_args(args: &[OsString]) -> Result<(), SandboxError> {
    let (rw_paths, program, cmd_args) = parse_sandbox_exec_args(args)?;
    apply_landlock(&rw_paths)?;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&program).args(&cmd_args).exec();
        Err(SandboxError::Io(err))
    }
    #[cfg(not(unix))]
    {
        let _ = (program, cmd_args);
        Err(SandboxError::Unavailable(
            "sandbox-exec is only supported on Unix".to_string(),
        ))
    }
}

fn parse_sandbox_exec_args(
    args: &[OsString],
) -> Result<(Vec<PathBuf>, OsString, Vec<OsString>), SandboxError> {
    let mut rw_paths = Vec::new();
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--" {
            idx += 1;
            break;
        }
        if arg == "--rw" {
            let next = args.get(idx + 1).ok_or_else(|| {
                SandboxError::InvalidArgs("`--rw` requires a path argument".to_string())
            })?;
            rw_paths.push(PathBuf::from(next));
            idx += 2;
        } else {
            return Err(SandboxError::InvalidArgs(format!(
                "unexpected argument `{}` before `--`",
                arg.to_string_lossy()
            )));
        }
    }

    let program = args
        .get(idx)
        .ok_or_else(|| SandboxError::InvalidArgs("missing `<program>` after `--`".to_string()))?
        .clone();
    let cmd_args = args[idx + 1..].to_vec();
    Ok((rw_paths, program, cmd_args))
}

#[cfg(target_os = "linux")]
fn apply_landlock(rw_paths: &[PathBuf]) -> Result<(), SandboxError> {
    use landlock::{
        Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr, ABI,
    };

    let abi = ABI::V5;
    let read_access = AccessFs::from_read(abi);
    let dir_rw_access = AccessFs::from_all(abi);
    let file_rw_access =
        (AccessFs::from_read(abi) | AccessFs::from_write(abi)) & AccessFs::from_file(abi);

    let mut ruleset = Ruleset::default()
        .handle_access(dir_rw_access)
        .map_err(|e| SandboxError::Ruleset(e.to_string()))?
        .create()
        .map_err(|e| SandboxError::Ruleset(e.to_string()))?;

    let root_fd = PathFd::new("/").map_err(|e| SandboxError::Ruleset(e.to_string()))?;
    ruleset = ruleset
        .add_rule(PathBeneath::new(root_fd, read_access))
        .map_err(|e| SandboxError::Ruleset(e.to_string()))?;

    for path in rw_paths {
        if !path.exists() {
            continue;
        }
        let access = if path.is_dir() {
            dir_rw_access
        } else {
            file_rw_access
        };
        let fd = PathFd::new(path)
            .map_err(|e| SandboxError::Ruleset(format!("{}: {e}", path.display())))?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| SandboxError::Ruleset(format!("{}: {e}", path.display())))?;
    }

    ruleset
        .restrict_self()
        .map_err(|e| SandboxError::Ruleset(e.to_string()))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_landlock(_rw_paths: &[PathBuf]) -> Result<(), SandboxError> {
    Err(SandboxError::Unavailable(
        "landlock is only supported on Linux".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_mode_parses_case_insensitively() {
        assert_eq!("auto".parse::<SandboxMode>().unwrap(), SandboxMode::Auto);
        assert_eq!(
            "REQUIRED".parse::<SandboxMode>().unwrap(),
            SandboxMode::Required
        );
        assert_eq!(" off ".parse::<SandboxMode>().unwrap(), SandboxMode::Off);
        assert!("unknown".parse::<SandboxMode>().is_err());
    }

    #[test]
    fn off_and_auto_degrade_while_required_fails_closed() {
        let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        fs::create_dir_all(&target_dir).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("landlock-test-")
            .tempdir_in(&target_dir)
            .unwrap();
        let mut spec = ManagedSandboxSpec::new(
            SandboxMode::Off,
            tmp.path().join("repo"),
            tmp.path().join("worktrees"),
            "proj-1",
            Some("brief-1".to_string()),
        );
        spec.home_dir = Some(tmp.path().join("home"));
        fs::create_dir_all(&spec.repo_root).unwrap();

        let unsupported = SandboxProbeStatus {
            supported: false,
            detail: "kernel too old".to_string(),
        };

        let (prog, args) = wrap_command_with_probe(
            Some(&spec),
            OsStr::new("pi"),
            &[OsString::from("--mode")],
            &unsupported,
        )
        .unwrap();
        assert_eq!(prog, OsStr::new("pi"));
        assert_eq!(args, vec![OsString::from("--mode")]);

        spec.mode = SandboxMode::Auto;
        let (prog, args) = wrap_command_with_probe(
            Some(&spec),
            OsStr::new("pi"),
            &[OsString::from("--mode")],
            &unsupported,
        )
        .unwrap();
        assert_eq!(prog, OsStr::new("pi"));
        assert_eq!(args, vec![OsString::from("--mode")]);

        spec.mode = SandboxMode::Required;
        let err = wrap_command_with_probe(
            Some(&spec),
            OsStr::new("pi"),
            &[OsString::from("--mode")],
            &unsupported,
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::Unavailable(_)));
    }

    #[test]
    fn resolve_writable_paths_includes_allowlist_and_expands_tilde() {
        let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        fs::create_dir_all(&target_dir).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("landlock-test-")
            .tempdir_in(&target_dir)
            .unwrap();
        let repo = tmp.path().join("repo");
        let worktrees = tmp.path().join("worktrees");
        let home = tmp.path().join("home");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(home.join("custom-cache")).unwrap();

        let mut spec = ManagedSandboxSpec::new(
            SandboxMode::Auto,
            repo.clone(),
            worktrees.clone(),
            "proj-1",
            Some("brief-1".to_string()),
        );
        spec.home_dir = Some(home.clone());
        spec.extra_writable_paths = vec![PathBuf::from("~/custom-cache")];

        let paths = spec.resolve_writable_paths().unwrap();
        assert!(paths.contains(&fs::canonicalize(worktrees.join("proj-1")).unwrap()));
        assert!(paths.contains(&fs::canonicalize(repo.join(".git")).unwrap()));
        assert!(paths.contains(&fs::canonicalize(repo.join(".scratch/brief-1")).unwrap()));
        assert!(
            !home.join("worktrees/brief-1-integration").exists(),
            "sandbox must not create an unmanaged empty directory under ~/worktrees"
        );
        assert!(paths.contains(&fs::canonicalize(home.join(".pi")).unwrap()));
        assert!(paths.contains(&fs::canonicalize(home.join("custom-cache")).unwrap()));
        assert!(!paths.contains(&fs::canonicalize(&repo).unwrap()));

        // When a managed symlink exists, its canonical target and ~/worktrees are allowlisted.
        #[cfg(unix)]
        {
            let subagents = worktrees.join("proj-1/brief-1-subagents");
            fs::create_dir_all(&subagents).unwrap();
            fs::create_dir_all(home.join("worktrees")).unwrap();
            std::os::unix::fs::symlink(&subagents, home.join("worktrees/brief-1-integration"))
                .unwrap();
            let paths = spec.resolve_writable_paths().unwrap();
            assert!(paths.contains(&fs::canonicalize(&subagents).unwrap()));
            assert!(paths.contains(&fs::canonicalize(home.join("worktrees")).unwrap()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_writable_paths_includes_worktree_top_level_symlinks_and_skips_special_or_dangling() {
        use std::os::unix::fs::symlink;

        let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        fs::create_dir_all(&target_dir).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("landlock-symlink-test-")
            .tempdir_in(&target_dir)
            .unwrap();
        let repo = tmp.path().join("repo");
        let worktrees = tmp.path().join("worktrees");
        let wt = worktrees.join("proj-1/wt-1");
        let home = tmp.path().join("home");
        let external = tmp.path().join("external-dataset");

        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("runs")).unwrap();
        fs::create_dir_all(&external).unwrap();
        fs::create_dir_all(&wt).unwrap();

        // `.git` and `.pi` symlinks must be skipped even if they point elsewhere.
        let skipped_git = tmp.path().join("skipped-git");
        let skipped_pi = tmp.path().join("skipped-pi");
        fs::create_dir_all(&skipped_git).unwrap();
        fs::create_dir_all(&skipped_pi).unwrap();
        symlink(&skipped_git, wt.join(".git")).unwrap();
        symlink(&skipped_pi, wt.join(".pi")).unwrap();

        // Direct symlink to `<repo_root>/runs`.
        symlink(repo.join("runs"), wt.join("runs")).unwrap();

        // Secondary symlink: `<wt>/dataset` -> `<repo>/dataset-link` -> `<external>`.
        symlink(&external, repo.join("dataset-link")).unwrap();
        symlink(repo.join("dataset-link"), wt.join("dataset")).unwrap();

        // Relative symlink inside worktree's parent tree.
        let rel_target = tmp.path().join("rel-cache");
        fs::create_dir_all(&rel_target).unwrap();
        symlink(PathBuf::from("../../../rel-cache"), wt.join("rel-cache")).unwrap();

        // Dangling symlink must be skipped without error.
        symlink(tmp.path().join("does-not-exist"), wt.join("broken")).unwrap();

        let mut spec = ManagedSandboxSpec::new(
            SandboxMode::Auto,
            repo.clone(),
            worktrees,
            "proj-1",
            Some("brief-1".to_string()),
        )
        .with_worktree_path(&wt);
        spec.home_dir = Some(home);

        let paths = spec.resolve_writable_paths().unwrap();
        assert!(paths.contains(&fs::canonicalize(repo.join("runs")).unwrap()));
        assert!(paths.contains(&fs::canonicalize(&external).unwrap()));
        assert!(paths.contains(&fs::canonicalize(&rel_target).unwrap()));
        assert!(!paths.contains(&fs::canonicalize(&skipped_git).unwrap()));
        assert!(!paths.contains(&fs::canonicalize(&skipped_pi).unwrap()));
        assert!(!paths.contains(&fs::canonicalize(&repo).unwrap()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_sandbox_enforces_write_boundaries_for_child_and_grandchild() {
        let probe = SandboxProbeStatus::probe();
        if !probe.supported {
            eprintln!("skipping real landlock test: {}", probe.detail);
            return;
        }

        let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        fs::create_dir_all(&target_dir).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix("landlock-test-")
            .tempdir_in(&target_dir)
            .unwrap();
        let repo = tmp.path().join("repo");
        let worktrees = tmp.path().join("worktrees");
        let home = tmp.path().join("home");
        let sibling = tmp.path().join("sibling-ref");

        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("ref.txt"), "sibling-content\n").unwrap();

        let mut spec = ManagedSandboxSpec::new(
            SandboxMode::Required,
            repo.clone(),
            worktrees.clone(),
            "proj-1",
            Some("brief-1".to_string()),
        );
        spec.home_dir = Some(home.clone());
        let rw_paths = spec.resolve_writable_paths().unwrap();

        let wt_target = worktrees.join("proj-1/wt-file.txt");
        let git_target = repo.join(".git/test-marker");
        let scratch_target = repo.join(".scratch/brief-1/note.md");
        let blocked_target = repo.join("src/blocked.rs");
        let sibling_file = sibling.join("ref.txt");
        let repo_src = repo.join("src/lib.rs");

        // Script executed inside the Landlock sandbox (and spawning a grandchild `sh -c`).
        let script = format!(
            "set -e
             cat '{sibling}' >/dev/null
             cat '{repo_src}' >/dev/null
             echo ok > '{wt}'
             echo ok > '{git}'
             echo ok > '{scratch}'
             /bin/sh -c \"echo nope > '{blocked}'\" 2>/dev/null && exit 99
             exit 0",
            sibling = sibling_file.display(),
            repo_src = repo_src.display(),
            wt = wt_target.display(),
            git = git_target.display(),
            scratch = scratch_target.display(),
            blocked = blocked_target.display(),
        );

        let mut exec_args: Vec<OsString> = Vec::new();
        for p in &rw_paths {
            exec_args.push(OsString::from("--rw"));
            exec_args.push(p.as_os_str().to_os_string());
        }
        exec_args.push(OsString::from("--"));
        exec_args.push(OsString::from("/bin/sh"));
        exec_args.push(OsString::from("-c"));
        exec_args.push(OsString::from(script));

        let serialized = serde_json::to_string(
            &exec_args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap();

        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("sandbox::tests::landlock_child_entrypoint")
            .arg("--nocapture")
            .env("PANEL_SANDBOX_TEST_ARGS", serialized)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "sandbox child failed (status={}): stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(wt_target.exists());
        assert!(git_target.exists());
        assert!(scratch_target.exists());
        assert!(!blocked_target.exists());
    }

    #[test]
    fn landlock_child_entrypoint() {
        let Ok(raw) = std::env::var("PANEL_SANDBOX_TEST_ARGS") else {
            return;
        };
        let parsed: Vec<String> = serde_json::from_str(&raw).unwrap();
        let os_args: Vec<OsString> = parsed.into_iter().map(OsString::from).collect();
        let err = run_sandbox_exec_from_args(&os_args).unwrap_err();
        panic!("exec failed: {err}");
    }
}
