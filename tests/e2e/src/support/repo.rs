//! A real temporary multi-module Git repository.
//!
//! The suite runs against actual Git: worktrees, branches, merges and conflicts. The repository is
//! three Rust modules plus a `scripts/check.sh` verification command that fails until the marker it
//! is given appears in the file it is given — which is what makes Phase A a *real* failing test
//! command rather than an assertion the harness talks itself into.

use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// One temporary repository, rooted at `<temp>/repo`.
pub struct TempRepo {
    dir: TempDir,
    root: PathBuf,
}

impl TempRepo {
    /// Create the fixture repository with a first commit on `main`.
    pub fn init() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).expect("repo dir");
        let repo = Self { dir, root };
        repo.git(&["init", "--initial-branch=main", "--quiet"]);
        repo.write(
            "README.md",
            "# demo repository\n\nThree modules, one feature branch plan.\n",
        );
        repo.write(
            "scripts/check.sh",
            "#!/usr/bin/env bash\n# Usage: check.sh <path> <marker>\n\
             # Exits 0 only when <path> carries <marker>: the Phase A/B verification command every\n\
             # ticket of this fixture uses.\n\
             set -euo pipefail\n\
             target=\"$1\"\n\
             marker=\"$2\"\n\
             if grep -q \"$marker\" \"$target\"; then\n  \
             echo \"check: $target carries $marker\"\n  \
             exit 0\n\
             fi\n\
             echo \"check: $target is missing $marker\" >&2\n\
             exit 1\n",
        );
        for (module, item) in [
            ("alpha", "alpha_base"),
            ("beta", "beta_base"),
            ("gamma", "gamma_base"),
        ] {
            repo.write(
                &format!("crates/{module}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{module}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                ),
            );
            repo.write(
                &format!("crates/{module}/src/lib.rs"),
                &format!("pub fn {item}() -> u32 {{\n    0\n}}\n"),
            );
        }
        repo.commit_all("initial commit");
        repo
    }

    /// The repository root (the developer's main working tree).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The temporary directory that contains the repository, the panel home and the state dir.
    pub fn temp_dir(&self) -> &Path {
        self.dir.path()
    }

    /// Write one file, creating parents.
    pub fn write(&self, relative: &str, contents: &str) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent dir");
        }
        std::fs::write(&path, contents).expect("write fixture file");
    }

    /// Read one file of the main working tree.
    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.root.join(relative)).unwrap_or_default()
    }

    /// Stage everything and commit, returning the new HEAD.
    pub fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", message]);
        self.head_sha()
    }

    /// The current `HEAD` commit sha.
    pub fn head_sha(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    /// Run `git` in the repository, panicking on failure, returning trimmed stdout.
    pub fn git(&self, args: &[&str]) -> String {
        let output = git_command(&self.root, args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

/// The commit identity the fixture repository and the harness commit with.
pub const REPO_IDENTITY: (&str, &str) = ("panel e2e", "panel-e2e@example.test");

/// The commit identity the scripted agent (`scripted-pi`) commits with.
///
/// A different name from [`REPO_IDENTITY`] so the two histories stay tellable apart in `git log`, and
/// the *same* wrapper: the harness's commits and the agent's commits land in one repository, so a
/// flag added on one side only would silently diverge them.
pub const AGENT_IDENTITY: (&str, &str) = ("scripted pi", "pi@example.test");

/// Run `git` in the repository, panicking on failure, returning trimmed stdout.
pub fn git_command(cwd: &Path, args: &[&str]) -> std::process::Output {
    git_command_as(cwd, REPO_IDENTITY, args)
}

/// Run `git` with `identity`, the pinned flags every commit in this suite is made with, and `args`.
///
/// The identity and `commit.gpgsign=false` are pinned so a host without a global Git identity (or
/// with signing on) still gets real commits; `GIT_TERMINAL_PROMPT=0` keeps a credential prompt from
/// hanging the suite. Both call sites — the fixture repository and the scripted agent — go through
/// here, so those flags cannot drift apart.
pub fn git_command_as(cwd: &Path, identity: (&str, &str), args: &[&str]) -> std::process::Output {
    let (name, email) = identity;
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["-c", &format!("user.name={name}")])
        .args(["-c", &format!("user.email={email}")])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}

/// Run `git` as the scripted agent does and return stdout **and** stderr, untrimmed.
///
/// A committed repair reads Git's own words — `CONFLICT (content): Merge conflict in <path>` — so the
/// combined stream is what its call sites want.
pub fn agent_git_output(cwd: &Path, args: &[&str]) -> String {
    let output = git_command_as(cwd, AGENT_IDENTITY, args);
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}
