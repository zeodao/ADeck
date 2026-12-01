//! Scenario 5 — the pure Rust `AgyCliBackend` seam (ADR-0012), end to end over the wire.
//!
//! The Hub's own [`BlindMcpClient`] calls the production `solution-mcp` JSON-RPC surface
//! ([`McpServer`] + [`solution_mcp::JobManager`]) over HTTP, and the job runs
//! `ValidatingBackendWrapper<AgyCliBackend>` — the exact backend stack `solution-mcp`'s binary
//! composes. The only replacement is the model: a deterministic executable stub `agy` script that
//! records its argv, working directory and directory listing on every invocation.
//!
//! Proven here:
//!
//! * the fixed invocation contract: `--print --mode plan --disable-slash-commands --output-format
//!   text --json-schema <schema> --project <project>`, prompt last, and **no** history flag
//!   (`--continue` / `--conversation` / `--resume`);
//! * every attempt runs in a fresh, empty temporary `cwd` that is not the server's own directory;
//! * a schema-violating first answer is repaired by exactly **one** self-repair retry carrying the
//!   precise diagnostic, and the Hub receives the repaired `ProposalBody`;
//! * the blind inputs only: the Worker's proposal bytes never reach `agy`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use panel_e2e::support::fixtures::{
    mcp_proposal, requirement_brief, sanitized_repo_facts, WORKER_PROPOSAL_MARKER,
};
use panel_e2e::support::mcp::McpStand;
use panel_hub::{BlindMcpClient, McpCallPolicy};
use solution_mcp::{
    AgyCliBackend, AgyCliConfig, McpProposal, ProposalSource, SolutionBackend,
    ValidatingBackendWrapper,
};

const PROJECT: &str = "panel-solution-mcp-e2e";
const HISTORY_FLAGS: [&str; 3] = ["--continue", "--conversation", "--resume"];

/// One stub `agy` and the per-call records it leaves.
struct AgyStub {
    dir: tempfile::TempDir,
}

impl AgyStub {
    /// A stub whose call `n` answers the contents of `reply.<n>`.
    fn new(replies: &[String]) -> Self {
        let dir = tempfile::tempdir().expect("stub dir");
        for (index, reply) in replies.iter().enumerate() {
            std::fs::write(dir.path().join(format!("reply.{}", index + 1)), reply)
                .expect("write reply");
        }
        let out = dir.path().display().to_string();
        let script = format!(
            "#!/bin/sh\n\
             out='{out}'\n\
             n=$(cat \"$out/count\" 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo \"$n\" > \"$out/count\"\n\
             printf '%s\\0' \"$@\" > \"$out/argv.$n\"\n\
             pwd > \"$out/cwd.$n\"\n\
             ls -A > \"$out/entries.$n\"\n\
             cat \"$out/reply.$n\"\n"
        );
        let binary = dir.path().join("agy");
        std::fs::write(&binary, script).expect("write stub");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub");
        Self { dir }
    }

    fn binary(&self) -> PathBuf {
        self.dir.path().join("agy")
    }

    fn calls(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("count"))
            .ok()
            .and_then(|raw| raw.trim().parse().ok())
            .unwrap_or(0)
    }

    fn argv(&self, call: usize) -> Vec<String> {
        let raw = std::fs::read(self.dir.path().join(format!("argv.{call}"))).expect("argv");
        raw.split(|byte| *byte == 0)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect()
    }

    fn cwd(&self, call: usize) -> PathBuf {
        PathBuf::from(
            std::fs::read_to_string(self.dir.path().join(format!("cwd.{call}")))
                .expect("cwd")
                .trim(),
        )
    }

    fn entries(&self, call: usize) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("entries.{call}"))).expect("entries")
    }
}

/// The value following `flag` in `argv`.
fn flag_value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter()
        .position(|arg| arg == flag)
        .and_then(|index| argv.get(index + 1))
        .map(String::as_str)
}

fn assert_invocation_contract(argv: &[String], arena: &Path, stub: &AgyStub, call: usize) {
    for flag in ["--print", "--disable-slash-commands"] {
        assert!(
            argv.iter().any(|arg| arg == flag),
            "call {call} lacks {flag}: {argv:?}"
        );
    }
    assert_eq!(flag_value(argv, "--mode"), Some("plan"), "call {call}");
    assert_eq!(
        flag_value(argv, "--output-format"),
        Some("text"),
        "call {call}"
    );
    assert_eq!(flag_value(argv, "--project"), Some(PROJECT), "call {call}");
    let schema = flag_value(argv, "--json-schema").expect("a --json-schema value");
    let schema: serde_json::Value =
        serde_json::from_str(schema).expect("the --json-schema value is a JSON schema");
    assert!(schema.is_object(), "call {call}: schema is an object");
    for flag in HISTORY_FLAGS {
        assert!(
            !argv.iter().any(|arg| arg == flag),
            "call {call} must carry no history flag, found {flag}"
        );
    }

    let cwd = stub.cwd(call);
    assert_ne!(
        cwd, arena,
        "call {call} must not run in the server's directory"
    );
    assert_ne!(
        cwd,
        stub.dir.path(),
        "call {call} must not run in the stub's directory"
    );
    assert!(
        stub.entries(call).trim().is_empty(),
        "call {call} must run in an empty cwd, found {:?}",
        stub.entries(call)
    );
    assert!(
        !cwd.exists(),
        "call {call}'s isolated cwd `{}` must be deleted after the call",
        cwd.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agy_cli_backend_runs_blind_isolated_and_repairs_once() {
    let proposal = mcp_proposal();
    let valid = serde_json::to_string(&McpProposal {
        source: ProposalSource::SolutionMcp,
        body: proposal.clone(),
    })
    .expect("serialize the valid answer");
    let mut missing_assumptions = proposal.clone();
    missing_assumptions.assumptions.clear();
    let invalid = serde_json::to_string(&McpProposal {
        source: ProposalSource::SolutionMcp,
        body: missing_assumptions,
    })
    .expect("serialize the invalid answer");

    let stub = AgyStub::new(&[invalid, valid]);
    let backend = ValidatingBackendWrapper::new(AgyCliBackend::new(AgyCliConfig {
        binary: stub.binary(),
        project: PROJECT.to_string(),
        model: None,
        effort: None,
        timeout: Duration::from_secs(20),
    }));
    let mcp = McpStand::start_with_backend(Arc::new(backend) as Arc<dyn SolutionBackend>).await;

    let client =
        BlindMcpClient::new(mcp.url.clone(), mcp.token.clone()).with_policy(McpCallPolicy {
            solution_budget: Duration::from_secs(30),
            ..McpCallPolicy::default()
        });
    let brief = requirement_brief("project_00e2e0000000beef", "brief-agy-01");
    let facts = sanitized_repo_facts("brief-agy-01", &"a".repeat(40));
    let ticket = client
        .submit_blind_solution(&brief, &facts)
        .await
        .expect("solution-mcp queues the blind job");
    let delivered = client
        .await_blind_solution(&ticket)
        .await
        .expect("the repaired proposal is delivered");

    assert_eq!(
        delivered, proposal,
        "the Hub receives the repaired ProposalBody"
    );
    assert_eq!(stub.calls(), 2, "exactly one self-repair retry");

    let server_dir = std::env::current_dir().expect("cwd");
    let first = stub.argv(1);
    let second = stub.argv(2);
    assert_invocation_contract(&first, &server_dir, &stub, 1);
    assert_invocation_contract(&second, &server_dir, &stub, 2);
    assert_ne!(
        stub.cwd(1),
        stub.cwd(2),
        "each attempt gets its own fresh cwd"
    );

    let first_prompt = first.last().expect("prompt");
    let repair_prompt = second.last().expect("prompt");
    assert!(
        !first_prompt.contains("previous reply was rejected"),
        "the first attempt carries no repair feedback"
    );
    assert!(
        repair_prompt.contains("previous reply was rejected")
            && repair_prompt.contains("assumptions must not be empty"),
        "the retry carries the exact schema diagnostic"
    );
    for prompt in [first_prompt, repair_prompt] {
        assert!(
            prompt.contains("brief-agy-01"),
            "the blind brief reaches agy"
        );
        assert!(
            !prompt.contains(WORKER_PROPOSAL_MARKER),
            "the Worker proposal never reaches agy"
        );
    }
}
