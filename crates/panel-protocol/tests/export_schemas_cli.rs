//! The `export_schemas` CLI is the CI contract gate, so its exit codes are part of AC 03-5:
//! `--check` must exit `0` when the committed artifacts match the Rust types and `1` when they
//! drift, and a malformed invocation must not be mistaken for a schema verdict.
//!
//! These tests drive the compiled binary (`CARGO_BIN_EXE_export_schemas`) rather than
//! `src/bin/export_schemas.rs` internals: the seam is the process boundary CI actually calls.
//! The drift case points the binary at a scratch tree via `PANEL_PROTOCOL_EXPORT_ROOT`, so it
//! observes the real exit code without mutating the committed artifacts.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

/// The binary path Cargo builds for this package, so the test exercises the shipped CLI.
const BIN: &str = env!("CARGO_BIN_EXE_export_schemas");

/// The artifact-root override the binary reads, mirroring `ROOT_OVERRIDE_ENV` in the binary.
const ROOT_OVERRIDE_ENV: &str = "PANEL_PROTOCOL_EXPORT_ROOT";

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("the export_schemas binary runs")
}

/// Runs the binary against `root` instead of the repository root.
fn run_in(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env(ROOT_OVERRIDE_ENV, root)
        .output()
        .expect("the export_schemas binary runs")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// A per-test scratch artifact tree, removed when the test ends.
struct ScratchRoot(PathBuf);

impl ScratchRoot {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the epoch")
            .subsec_nanos();
        let path = std::env::temp_dir().join(format!(
            "panel-export-cli-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("the scratch root is created");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn check_exits_zero_when_the_committed_artifacts_are_up_to_date() {
    let output = run(&["--check"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "--check must pass on a committed tree; stderr: {}",
        stderr(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("up to date"),
        "a passing check says so on stdout"
    );
}

#[test]
fn an_unknown_flag_exits_two() {
    let output = run(&["--verify"]);

    assert_eq!(
        output.status.code(),
        Some(2),
        "an unknown flag is a usage error, never a schema verdict"
    );
    assert!(
        stderr(&output).contains("--verify"),
        "the error names the offending flag"
    );
}

#[test]
fn a_bare_invocation_and_two_flags_are_usage_errors() {
    let bare = run(&[]);
    assert_eq!(bare.status.code(), Some(2), "no flag is a usage error");
    assert!(
        stderr(&bare).contains("Usage:"),
        "the usage text is printed"
    );

    let both = run(&["--check", "--write"]);
    assert_eq!(both.status.code(), Some(2), "exactly one flag may be given");
}

#[test]
fn help_exits_zero() {
    let output = run(&["--help"]);

    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("export_schemas --check"));
}

#[test]
fn check_exits_one_when_a_committed_artifact_has_drifted() {
    let root = ScratchRoot::new("drift");

    let written = run_in(root.path(), &["--write"]);
    assert_eq!(
        written.status.code(),
        Some(0),
        "writing the scratch tree succeeds; stderr: {}",
        stderr(&written)
    );
    let baseline = run_in(root.path(), &["--check"]);
    assert_eq!(
        baseline.status.code(),
        Some(0),
        "a freshly written tree is the zero-drift baseline; stderr: {}",
        stderr(&baseline)
    );

    let modified = root
        .path()
        .join("schemas/json/HubCommandEnvelope.schema.json");
    let mut contents = fs::read_to_string(&modified).expect("the artifact exists");
    contents.push('\n');
    fs::write(&modified, contents).expect("the drift is written");
    let missing = root.path().join("schemas/json/AttentionCard.schema.json");
    fs::remove_file(&missing).expect("the artifact is removed");

    let drifted = run_in(root.path(), &["--check"]);
    let problems = stderr(&drifted);
    assert_eq!(
        drifted.status.code(),
        Some(1),
        "drift is a schema verdict, exit 1; stderr: {problems}"
    );
    assert!(
        problems.contains("modified: schemas/json/HubCommandEnvelope.schema.json"),
        "the verdict names the modified artifact: {problems}"
    );
    assert!(
        problems.contains("missing: schemas/json/AttentionCard.schema.json"),
        "the verdict names the missing artifact: {problems}"
    );
}
