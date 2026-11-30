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

    /// The main working tree's branch name.
    pub fn current_branch(&self) -> String {
        self.git(&["rev-parse", "--abbrev-ref", "HEAD"])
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

    /// Run `git` in the repository without asserting success.
    pub fn try_git(&self, args: &[&str]) -> (bool, String) {
        let output = git_command(&self.root, args);
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    /// The `git` binary the suite shells out to (resolved from `PATH`, like the Worker does).
    pub fn git_program() -> PathBuf {
        PathBuf::from("git")
    }
}

/// Run `git` with the identity the fixture commits with, so a host without a global Git identity
/// still gets real commits.
pub fn git_command(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            "user.name=panel e2e",
            "-c",
            "user.email=panel-e2e@example.test",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}
