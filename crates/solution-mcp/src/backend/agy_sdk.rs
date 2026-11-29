//! The `AntigravitySdkBackend`: one stateless `runners/agy_runner.py` subprocess per job.
//!
//! Python SDK state must never leak across concurrent tasks, and a hung model call must never
//! outlive its job, so each call is a fresh child process:
//!
//! 1. spawn the runner as the leader of its own process group (`process_group(0)`) with
//!    `kill_on_drop(true)`,
//! 2. write the `McpSolutionInput` JSON to `stdin` (plus `schema_error_feedback` on a repair
//!    attempt) and close `stdin`, so the runner's `sys.stdin.read()` sees EOF,
//! 3. read `stdout` under [`tokio::time::timeout`] with the job timeout,
//! 4. on timeout, SIGKILL the whole process group and reap the leader — zero zombies, including
//!    any helper processes the SDK forked.
//!
//! Only `stdout` is data; every diagnostic the runner prints goes to `stderr` and is quoted back
//! in the error when the runner exits non-zero.
//!
//! The runner path is `runners/agy_runner.py` next to this crate, overridable with
//! `SOLUTION_MCP_RUNNER_PATH` (or entirely replaced through [`AntigravitySdkBackend::with_command`]
//! when the operator ships a different runner binary).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::backend::process_group::terminate_process_group;
use crate::{BackendError, McpSolutionInput, SolutionBackend};

/// Environment variable naming the runner script, for operators who relocate it.
pub const RUNNER_PATH_ENV: &str = "SOLUTION_MCP_RUNNER_PATH";

/// The Python interpreter the shipped runner is started with.
pub const PYTHON: &str = "python3";

/// How long the pipes may stay open once the runner itself has exited.
///
/// A runner that leaves a descendant holding `stdout` open would otherwise hang the read forever,
/// which is exactly the leak the job timeout exists to prevent.
const STDIO_GRACE: Duration = Duration::from_secs(5);

/// How much of the runner's `stderr` is quoted back in a failure diagnostic.
const STDERR_EXCERPT_CHARS: usize = 2_000;

/// Where the shipped runner script lives, when `SOLUTION_MCP_RUNNER_PATH` is not set.
///
/// The installed layout is the one that matters for a deployed binary: `runners/agy_runner.py`
/// next to the `solution-mcp` executable. Development and tests fall back to the crate directory,
/// which is where the script is checked in.
pub fn default_runner_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("runners/agy_runner.py");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("runners/agy_runner.py")
}

/// Supervises one `agy_runner.py` child process per [`SolutionBackend::generate_proposal`] call.
#[derive(Debug, Clone)]
pub struct AntigravitySdkBackend {
    program: PathBuf,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    job_timeout: Duration,
}

impl AntigravitySdkBackend {
    /// The shipped Python runner, started as `python3 runners/agy_runner.py`.
    ///
    /// `SOLUTION_MCP_RUNNER_PATH` overrides the script location.
    pub fn from_python_runner(job_timeout: Duration) -> Self {
        let runner = std::env::var_os(RUNNER_PATH_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(default_runner_path);
        Self::with_python_runner(runner, job_timeout)
    }

    /// The program the runner is started with (`python3` for the shipped script).
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The arguments the runner is started with; the script path is the first one for
    /// [`Self::from_python_runner`] / [`Self::with_python_runner`].
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// The runner script this backend executes, when it runs a Python script.
    pub fn runner_script(&self) -> Option<&str> {
        self.args.first().map(String::as_str)
    }

    /// A specific Python runner script, started as `python3 <runner>`.
    pub fn with_python_runner(runner: impl Into<PathBuf>, job_timeout: Duration) -> Self {
        Self {
            program: PathBuf::from(PYTHON),
            args: vec![runner.into().to_string_lossy().into_owned()],
            envs: Vec::new(),
            job_timeout,
        }
    }

    /// A configured runner binary instead of the shipped Python script.
    pub fn with_command(
        program: impl Into<PathBuf>,
        args: Vec<String>,
        job_timeout: Duration,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            envs: Vec::new(),
            job_timeout,
        }
    }

    /// Sets an environment variable for every spawned runner (e.g. `AGY_RUNNER_MODE=mock`).
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    /// The hard per-call timeout the runner is supervised under.
    pub fn job_timeout(&self) -> Duration {
        self.job_timeout
    }

    /// Serializes `input` for the runner, adding the repair attempt's diagnosis when there is one.
    fn payload(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<Vec<u8>, BackendError> {
        let mut payload = serde_json::to_value(input).map_err(|error| {
            BackendError::Transport(format!("could not serialize the blind input: {error}"))
        })?;
        if let Some(feedback) = schema_error_feedback {
            if let Some(object) = payload.as_object_mut() {
                object.insert(
                    "schema_error_feedback".to_string(),
                    serde_json::Value::String(feedback.to_string()),
                );
            }
        }
        serde_json::to_vec(&payload).map_err(|error| {
            BackendError::Transport(format!("could not encode the input: {error}"))
        })
    }
}

#[async_trait]
impl SolutionBackend for AntigravitySdkBackend {
    async fn generate_proposal(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        let payload = self.payload(input, schema_error_feedback)?;
        let mut child = self.spawn_runner()?;
        // The leader's pid is the process-group id, because the runner is spawned with
        // `process_group(0)`; it is what the timeout kill signals.
        let group_id = child.id();

        let mut stdin = child.stdin.take().ok_or_else(|| {
            BackendError::Transport("the runner was spawned without a stdin pipe".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            BackendError::Transport("the runner was spawned without a stdout pipe".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            BackendError::Transport("the runner was spawned without a stderr pipe".to_string())
        })?;

        // Writing may block on a runner that never reads, so it happens off the supervisor's path;
        // dropping `stdin` at the end of the task is what closes the pipe and lets `sys.stdin.read()`
        // in the runner return.
        let writer = tokio::spawn(async move {
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.flush().await;
        });
        let stdout_reader = tokio::spawn(read_to_string(stdout));
        let stderr_reader = tokio::spawn(read_to_string(stderr));

        let status = match tokio::time::timeout(self.job_timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                kill_process_group(&mut child, group_id).await;
                abandon(writer, stdout_reader, stderr_reader);
                return Err(BackendError::Transport(format!(
                    "waiting for `{}` failed: {error}",
                    self.program.display()
                )));
            }
            Err(_elapsed) => {
                // SIGKILL the whole group, then reap the leader: a killed-but-unwaited child is a
                // zombie, and the job timeout must not leave one behind.
                kill_process_group(&mut child, group_id).await;
                abandon(writer, stdout_reader, stderr_reader);
                return Err(BackendError::Transport(format!(
                    "`{}` exceeded the {}s job timeout; its process group was killed and reaped",
                    self.program.display(),
                    self.job_timeout.as_secs_f64()
                )));
            }
        };

        let _ = writer.await;
        let stdout = finish(stdout_reader, "stdout").await?;
        let stderr = finish(stderr_reader, "stderr").await?;

        if !status.success() {
            return Err(BackendError::Failed(format!(
                "the runner exited with {status}; stderr: {}",
                excerpt(&stderr)
            )));
        }

        let proposal = stdout.trim();
        if proposal.is_empty() {
            return Err(BackendError::Failed(format!(
                "the runner exited successfully but wrote no proposal to stdout; stderr: {}",
                excerpt(&stderr)
            )));
        }

        Ok(proposal.to_string())
    }
}

impl AntigravitySdkBackend {
    /// Spawns one runner as the leader of a fresh process group, to be killed as a unit.
    fn spawn_runner(&self) -> Result<Child, BackendError> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.envs.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        command.spawn().map_err(|error| {
            BackendError::Transport(format!(
                "could not spawn `{}`: {error}",
                self.program.display()
            ))
        })
    }
}

/// Reads a pipe to EOF.
async fn read_to_string(mut pipe: impl AsyncReadExt + Unpin) -> std::io::Result<String> {
    let mut buffer = Vec::new();
    pipe.read_to_end(&mut buffer).await?;
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// Waits for one reader, giving up (and reporting) if a descendant is holding the pipe open.
async fn finish(
    reader: JoinHandle<std::io::Result<String>>,
    pipe: &str,
) -> Result<String, BackendError> {
    match tokio::time::timeout(STDIO_GRACE, reader).await {
        Ok(Ok(Ok(text))) => Ok(text),
        Ok(Ok(Err(error))) => Err(BackendError::Transport(format!(
            "could not read the runner's {pipe}: {error}"
        ))),
        Ok(Err(error)) => Err(BackendError::Transport(format!(
            "the runner's {pipe} reader failed: {error}"
        ))),
        Err(_elapsed) => Err(BackendError::Transport(format!(
            "the runner's {pipe} stayed open for {}s after it exited; a descendant is holding it",
            STDIO_GRACE.as_secs()
        ))),
    }
}

/// SIGKILLs the runner's process group and reaps the leader.
async fn kill_process_group(child: &mut Child, group_id: Option<u32>) {
    if let Some(group_id) = group_id {
        terminate_process_group(group_id);
    }
    // Belt and braces: also signal the leader directly, and always reap it so no zombie remains.
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// Drops the pipe tasks of an abandoned call.
fn abandon(
    writer: JoinHandle<()>,
    stdout_reader: JoinHandle<std::io::Result<String>>,
    stderr_reader: JoinHandle<std::io::Result<String>>,
) {
    writer.abort();
    stdout_reader.abort();
    stderr_reader.abort();
}

/// The first [`STDERR_EXCERPT_CHARS`] of a diagnostic stream.
fn excerpt(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "<empty>".to_string()
    } else {
        trimmed.chars().take(STDERR_EXCERPT_CHARS).collect()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Instant;

    use panel_protocol::{AssumptionProvenance, ProposalBody};

    use super::*;
    use crate::backend::{validate_output, McpProposal, ProposalSource, ValidatingBackendWrapper};
    use crate::support::{sample_brief, sample_input, sample_repo_facts};

    /// The runner script that ships with this crate.
    fn runner_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("runners/agy_runner.py")
    }

    /// A backend driving the shipped runner in its deterministic dry-run mode.
    fn mock_runner() -> AntigravitySdkBackend {
        AntigravitySdkBackend::with_python_runner(runner_path(), Duration::from_secs(30))
            .with_env("AGY_RUNNER_MODE", "mock")
    }

    /// A backend running an inline Python fixture instead of the shipped runner.
    fn python_fixture(script: &str, job_timeout: Duration) -> AntigravitySdkBackend {
        AntigravitySdkBackend::with_command(
            PYTHON,
            vec!["-c".to_string(), script.to_string()],
            job_timeout,
        )
    }

    fn alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    async fn read_pids(pid_file: &Path) -> Vec<u32> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(contents) = std::fs::read_to_string(pid_file) {
                let pids: Vec<u32> = contents
                    .split_whitespace()
                    .filter_map(|pid| pid.parse().ok())
                    .collect();
                if !pids.is_empty() {
                    return pids;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the fixture never reported its pids"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_until_dead(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(pid) {
            assert!(
                Instant::now() < deadline,
                "process {pid} survived the process-group kill (zombie or still running)"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn the_shipped_runner_embeds_the_anti_anchoring_system_prompt() {
        let script = std::fs::read_to_string(runner_path())
            .expect("runners/agy_runner.py ships with the crate");

        for needle in [
            "SYSTEM_PROMPT",
            "SanitizedRepoFacts",
            "verified_in_repo",
            "inferred",
            "solution_mcp",
            "schema_error_feedback",
            "AGY_RUNNER_MODE",
        ] {
            assert!(
                script.contains(needle),
                "the runner prompt must mention `{needle}`"
            );
        }
    }

    #[tokio::test]
    async fn the_shipped_runner_answers_the_blind_input_with_a_source_tagged_proposal() {
        let raw = mock_runner()
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the dry-run runner answers");

        let document: McpProposal = serde_json::from_str(&raw).expect("a source-tagged proposal");
        assert_eq!(document.source, ProposalSource::SolutionMcp);
        assert!(
            !document.body.assumptions.is_empty(),
            "assumptions are mandatory"
        );
        assert!(
            document
                .body
                .assumptions
                .iter()
                .any(|assumption| assumption.provenance == AssumptionProvenance::VerifiedInRepo),
            "a premise backed by public_contracts is classified verified_in_repo"
        );
        assert!(
            document
                .body
                .assumptions
                .iter()
                .any(|assumption| assumption.provenance == AssumptionProvenance::Inferred),
            "an extrapolated premise is classified inferred"
        );
        assert!(
            !document.body.understanding.is_empty(),
            "the runner restates the requirement"
        );
    }

    #[tokio::test]
    async fn the_dry_run_mode_is_deterministic_across_runs() {
        let backend = mock_runner();

        let first = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("answers");
        let second = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("answers");

        assert_eq!(first, second, "the mock mode is a deterministic dry run");
    }

    #[tokio::test]
    async fn the_dry_run_mode_can_exercise_the_repair_loop() {
        let backend = mock_runner().with_env("AGY_RUNNER_MOCK_FAIL", "empty-assumptions");

        let first = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("answers");
        let diagnostic = validate_output(&first).expect_err("the dry run emits a refusal first");

        let repaired = backend
            .generate_proposal(&sample_input(), Some(&diagnostic))
            .await
            .expect("answers");
        let body = validate_output(&repaired).expect("the repair attempt is valid");
        assert!(
            !body.assumptions.is_empty(),
            "the repaired dry run keeps the mandatory assumptions"
        );
    }

    #[tokio::test]
    async fn the_input_document_is_written_to_stdin_and_stdin_is_closed() {
        // `json.load(sys.stdin)` blocks until EOF, so a returned answer proves stdin was closed.
        let backend = python_fixture(
            "import json, sys; payload = json.load(sys.stdin); \
             print(json.dumps({'brief_id': payload['brief']['brief_id'], \
                               'module': payload['repo_facts']['public_contracts'][0]['path']}))",
            Duration::from_secs(30),
        );

        let raw = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the fixture read the whole input document");

        assert!(
            raw.contains("brief-42"),
            "the whole brief reached the runner: {raw}"
        );
        assert!(
            raw.contains("panel-protocol/src/wire.rs"),
            "so did the sanitized facts: {raw}"
        );
    }

    #[tokio::test]
    async fn the_schema_error_feedback_is_delivered_to_the_runner() {
        let backend = python_fixture(
            "import json, sys; payload = json.load(sys.stdin); \
             print(json.dumps({'feedback': payload.get('schema_error_feedback')}))",
            Duration::from_secs(30),
        );

        let raw = backend
            .generate_proposal(
                &sample_input(),
                Some("proposal.assumptions must not be empty"),
            )
            .await
            .expect("the fixture answers");

        assert!(
            raw.contains("proposal.assumptions must not be empty"),
            "the repair diagnosis reaches the runner verbatim: {raw}"
        );
    }

    #[tokio::test]
    async fn the_schema_error_feedback_is_absent_on_the_first_attempt() {
        let backend = python_fixture(
            "import json, sys; payload = json.load(sys.stdin); \
             print(json.dumps({'has_feedback': 'schema_error_feedback' in payload}))",
            Duration::from_secs(30),
        );

        let raw = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the fixture answers");

        assert!(
            raw.contains("false"),
            "a first attempt carries no feedback: {raw}"
        );
    }

    #[tokio::test]
    async fn a_runner_that_exceeds_the_job_timeout_is_killed_with_its_process_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("runner.pids");
        let script = format!(
            "import os, pathlib, subprocess, sys, time\n\
             sys.stdin.read()\n\
             helper = subprocess.Popen(['sleep', '120'])\n\
             pathlib.Path({:?}).write_text(f'{{os.getpid()}} {{helper.pid}}')\n\
             time.sleep(120)\n",
            pid_file.to_str().expect("utf-8 temp path")
        );
        let backend = python_fixture(&script, Duration::from_millis(800));
        let input = sample_input();

        let call = tokio::spawn(async move { backend.generate_proposal(&input, None).await });
        let pids = read_pids(&pid_file).await;
        assert_eq!(pids.len(), 2, "the runner plus the helper it spawned");

        let error = call
            .await
            .expect("the supervisor task did not panic")
            .expect_err("the hung runner is abandoned at the timeout");

        assert!(
            matches!(error, BackendError::Transport(_)),
            "a timeout is a transport failure: {error:?}"
        );
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("timeout") || diagnostic.contains("timed out"),
            "the diagnostic names the timeout: {diagnostic}"
        );
        for pid in pids {
            wait_until_dead(pid).await;
        }
    }

    #[tokio::test]
    async fn a_hung_runner_fails_the_job_in_the_job_manager_with_zero_processes_left() {
        use std::sync::Arc;

        use panel_protocol::McpJobStatus;

        use crate::job_manager::JobManager;
        use crate::token_auth::{McpTokenConfig, TokenRegistry};

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("runner.pid");
        let script = format!(
            "import os, pathlib, sys, time\n\
             sys.stdin.read()\n\
             pathlib.Path({:?}).write_text(str(os.getpid()))\n\
             time.sleep(120)\n",
            pid_file.to_str().expect("utf-8 temp path")
        );
        let backend = python_fixture(&script, Duration::from_millis(800));

        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            "mcp_live_test_token",
            1,
        ));
        let grant = registry
            .authenticate(Some("Bearer mcp_live_test_token"))
            .expect("registered");
        // The job manager's own timeout is far longer than the backend's, so the failure the job
        // records is the backend's process-group kill, not the manager's abandonment.
        let manager = JobManager::new(Arc::new(backend), Duration::from_secs(30));

        let queued = manager.submit(
            sample_brief(),
            sample_repo_facts(),
            grant.try_acquire().expect("within quota"),
        );
        let pid = read_pids(&pid_file).await[0];
        let finished = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let status = manager.status(&queued.task_id).expect("the task is known");
                if matches!(
                    status.status,
                    McpJobStatus::Succeeded | McpJobStatus::Failed
                ) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the job reached a terminal state");

        assert_eq!(finished.status, McpJobStatus::Failed);
        let diagnostic = finished.error.expect("a diagnostic is recorded");
        assert!(
            diagnostic.contains("timeout") || diagnostic.contains("timed out"),
            "the job records the timeout: {diagnostic}"
        );
        wait_until_dead(pid).await;
    }

    #[tokio::test]
    async fn a_runner_that_exits_non_zero_reports_its_stderr() {
        let backend = python_fixture(
            "import sys; sys.stderr.write('antigravity sdk is not installed\\n'); sys.exit(3)",
            Duration::from_secs(30),
        );

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("the runner failed");

        assert!(
            matches!(error, BackendError::Failed(_)),
            "an exited runner is a backend failure, not a transport one: {error:?}"
        );
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("antigravity sdk is not installed"),
            "the runner's stderr is quoted back: {diagnostic}"
        );
        assert!(
            diagnostic.contains('3'),
            "the exit status is named: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn a_runner_that_does_not_exist_is_a_transport_failure() {
        let backend = AntigravitySdkBackend::with_command(
            "/nonexistent/agy_runner",
            Vec::new(),
            Duration::from_secs(5),
        );

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("there is nothing to spawn");

        assert!(
            matches!(error, BackendError::Transport(_)),
            "an unspawnable runner is a transport failure: {error:?}"
        );
        assert!(
            !matches!(error, BackendError::Failed(_)),
            "and never a validation failure"
        );
    }

    #[tokio::test]
    async fn the_shipped_runner_satisfies_the_validated_seam() {
        let wrapper = ValidatingBackendWrapper::new(mock_runner());

        let raw = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the real runner produces a proposal the wrapper accepts");

        let body: ProposalBody = serde_json::from_str(&raw).expect("a bare ProposalBody");
        assert!(!body.assumptions.is_empty());
    }
}
