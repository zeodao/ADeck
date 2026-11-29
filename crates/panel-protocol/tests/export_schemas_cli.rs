//! The `export_schemas` CLI is the CI contract gate, so its exit codes are part of AC 03-5:
//! `--check` must exit `0` when the committed artifacts match the Rust types and non-zero when
//! they drift, and a malformed invocation must not be mistaken for a schema verdict.
//!
//! These tests drive the compiled binary (`CARGO_BIN_EXE_export_schemas`) rather than
//! `src/bin/export_schemas.rs` internals: the seam is the process boundary CI actually calls.

use std::process::{Command, Output};

/// The binary path Cargo builds for this package, so the test exercises the shipped CLI.
const BIN: &str = env!("CARGO_BIN_EXE_export_schemas");

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("the export_schemas binary runs")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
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
