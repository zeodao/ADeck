//! The shipped [`AgyCliBackend`]: one stateless `agy --print` child process per job.
//!
//! `solution-mcp` used to forward every request through a Python SDK runner
//! (`runners/agy_runner.py`). It never worked: `from antigravity import Client` resolves to Python's
//! stdlib easter egg, and the extra interpreter added a process layer without adding a capability.
//! `docs/adr/0012-solution-mcp-uses-pure-rust-agy-cli-backend.md` replaces it with the host's
//! Antigravity CLI, driven straight from Rust, so this crate is a single binary with zero Python
//! dependency.
//!
//! Isolation is the whole point of the subprocess, so every call gets two fresh things:
//!
//! * a **fresh empty working directory** ([`tempfile::tempdir`]), so the model cannot reach any host
//!   or workspace file, and
//! * a **dedicated process group** (`process_group(0)`) held by an RAII guard that SIGKILLs the
//!   group when the call succeeds, times out, or is cancelled (the future dropped), and that aborts
//!   the pipe reader tasks — no orphaned descendant may outlive the job that spawned it.
//!
//! Chat history is the other half. The command is always
//!
//! ```text
//! agy --print --mode plan --disable-slash-commands --output-format text
//!     --json-schema <ProposalBody schema> --project <project>
//!     --print-timeout <secs>s [--model <model>] [--effort <effort>] <prompt>
//! ```
//!
//! and never `--continue`, `--conversation` or `--resume`, so each invocation is a **fresh
//! single-turn session**: context cannot snowball across rounds. The only round that sees a previous
//! proposal is an explicit `refine_solution`, whose prompt carries the refinement context.
//!
//! `--project` (default `panel-solution-mcp`) keeps these blind proposals out of the operator's daily
//! interactive `agy` conversation list while leaving host authentication intact: only the project
//! selection is isolated, not the credential. Binary, project, model and effort are server-side
//! operator configuration, never per-brief protocol fields.
//!
//! The `ProposalBody` schema handed to `--json-schema` is
//! [`panel_protocol::proposal_body_schema_json`], so the CLI validates against exactly the Rust type
//! this crate, the Worker and the Hub agree on. The reply is still validated by
//! [`crate::backend::ValidatingBackendWrapper`]; a markdown fence is stripped here because a model
//! that wraps its JSON in prose is a formatting slip, not a schema violation.
//!
//! Pipes are bounded ([`MAX_STDOUT_BYTES`], [`MAX_STDERR_BYTES`]): a runaway CLI must not be able to
//! exhaust this server's memory.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;
use tokio::task::JoinHandle;

use crate::backend::process_group::terminate_process_group;
use crate::{BackendError, McpSolutionInput, SolutionBackend};

/// Environment variable naming the `agy` executable; resolved through `PATH` when it has no slash.
pub const BINARY_ENV: &str = "SOLUTION_MCP_AGY_BINARY";

/// Environment variable naming the isolated `agy` project the blind proposals land in.
pub const PROJECT_ENV: &str = "SOLUTION_MCP_AGY_PROJECT";

/// Environment variable selecting an `agy` model (`--model`).
pub const MODEL_ENV: &str = "SOLUTION_MCP_AGY_MODEL";

/// Environment variable selecting an `agy` reasoning effort (`--effort`).
pub const EFFORT_ENV: &str = "SOLUTION_MCP_AGY_EFFORT";

/// The default `agy` executable: the host's, authenticated the way the operator authenticated it.
pub const DEFAULT_BINARY: &str = "agy";

/// The default isolated project, which keeps automated proposals out of the operator's own list.
pub const DEFAULT_PROJECT: &str = "panel-solution-mcp";

/// The most `stdout` this backend will buffer (4 MiB).
pub const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;

/// The most `stderr` this backend will buffer (1 MiB).
pub const MAX_STDERR_BYTES: usize = 1024 * 1024;

/// How long the pipes may stay open once `agy` itself has exited.
///
/// A CLI that leaves a descendant holding `stdout` open would otherwise hang the read forever.
const STDIO_GRACE: Duration = Duration::from_secs(5);

/// How much of `agy`'s `stderr` is quoted back in a failure diagnostic.
const STDERR_EXCERPT_CHARS: usize = 2_000;

/// What one invocation of the host `agy` CLI needs.
///
/// Every field is operator configuration from the server's environment ([`Self::from_env`]); none is
/// reachable from a brief, so a `panel-hub` caller can never steer the host command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyCliConfig {
    /// The `agy` executable, or a name resolved through `PATH` (`SOLUTION_MCP_AGY_BINARY`).
    pub binary: PathBuf,
    /// The isolated `agy` project (`SOLUTION_MCP_AGY_PROJECT`).
    pub project: String,
    /// Optional `--model` (`SOLUTION_MCP_AGY_MODEL`).
    pub model: Option<String>,
    /// Optional `--effort` (`SOLUTION_MCP_AGY_EFFORT`).
    pub effort: Option<String>,
    /// The hard per-attempt timeout, also passed to `agy` as `--print-timeout`.
    pub timeout: Duration,
}

impl AgyCliConfig {
    /// Reads the configuration from `lookup` (the environment, injected so it is testable).
    ///
    /// An empty variable counts as unset, which is what `SOLUTION_MCP_AGY_MODEL=` in a shell means.
    pub fn from_env<F>(lookup: F, timeout: Duration) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let read = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        Self {
            binary: read(BINARY_ENV)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_BINARY)),
            project: read(PROJECT_ENV).unwrap_or_else(|| DEFAULT_PROJECT.to_string()),
            model: read(MODEL_ENV),
            effort: read(EFFORT_ENV),
            timeout,
        }
    }
}

/// Supervises one `agy --print` child process per [`SolutionBackend::generate_proposal`] call.
#[derive(Debug, Clone)]
pub struct AgyCliBackend {
    config: AgyCliConfig,
}

impl AgyCliBackend {
    /// A backend that runs `config`.
    pub fn new(config: AgyCliConfig) -> Self {
        Self { config }
    }

    /// A backend configured from `lookup`, with `timeout` as the per-attempt budget.
    pub fn from_env<F>(lookup: F, timeout: Duration) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::new(AgyCliConfig::from_env(lookup, timeout))
    }

    /// The configuration every invocation is built from.
    pub fn config(&self) -> &AgyCliConfig {
        &self.config
    }

    /// The exact argument vector of one invocation: fixed flags first, the prompt last.
    ///
    /// No `--continue`, `--conversation` or `--resume` is ever added: appending any of them would
    /// carry a previous session's history into the blind call.
    pub fn arguments(&self, prompt: &str) -> Vec<String> {
        let mut args = vec![
            "--print".to_string(),
            "--mode".to_string(),
            "plan".to_string(),
            "--disable-slash-commands".to_string(),
            "--output-format".to_string(),
            "text".to_string(),
            "--json-schema".to_string(),
            proposal_body_schema().to_string(),
            "--project".to_string(),
            self.config.project.clone(),
            "--print-timeout".to_string(),
            format!("{}s", self.config.timeout.as_secs().max(1)),
        ];
        if let Some(model) = &self.config.model {
            args.push("--model".to_string());
            args.push(model.clone());
        }
        if let Some(effort) = &self.config.effort {
            args.push("--effort".to_string());
            args.push(effort.clone());
        }
        args.push(prompt.to_string());
        args
    }

    /// The single-turn prompt handed to `agy`.
    ///
    /// The blind inputs are the `RequirementBrief` and the `SanitizedRepoFacts`, and nothing else:
    /// [`McpSolutionInput`] has no field that could carry a Worker proposal. `schema_error_feedback`
    /// is present only on the repair attempt; `refinement_context` only for `refine_solution`.
    pub fn prompt(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        let brief = encode(&input.brief, "the brief")?;
        let facts = encode(&input.repo_facts, "the sanitized facts")?;

        let mut prompt = String::new();
        prompt.push_str(ROLE_AND_RULES);
        prompt.push_str("\n\n## RequirementBrief\n```json\n");
        prompt.push_str(&brief);
        prompt.push_str("\n```\n\n## SanitizedRepoFacts\n```json\n");
        prompt.push_str(&facts);
        prompt.push_str("\n```\n");

        if !input.clarified_constraints.is_empty() {
            prompt.push_str(
                "\n## Clarified constraints (from /grill-with-docs Q&A and Commander notes)\n",
            );
            for constraint in &input.clarified_constraints {
                prompt.push_str("- ");
                prompt.push_str(constraint);
                prompt.push('\n');
            }
        }

        if !input.focus_hints.is_empty() {
            prompt.push_str("\n## Focus hints\n");
            for hint in &input.focus_hints {
                prompt.push_str("- ");
                prompt.push_str(hint);
                prompt.push('\n');
            }
        }

        if let Some(context) = &input.refinement_context {
            let previous = encode(&context.previous_proposal, "the previous proposal")?;
            prompt.push_str(
                "\n## Refinement context\nThis round replaces the proposal below. Keep what the \
                 feedback endorses, change what it rejects, and honour every conflict constraint \
                 exactly.\n\n### Previous proposal\n```json\n",
            );
            prompt.push_str(&previous);
            prompt.push_str("\n```\n\n### Feedback\n");
            prompt.push_str(&context.human_feedback);
            prompt.push_str("\n\n### Conflict constraints\n");
            if context.conflict_constraints.is_empty() {
                prompt.push_str("- (none)\n");
            } else {
                for constraint in &context.conflict_constraints {
                    prompt.push_str("- ");
                    prompt.push_str(constraint);
                    prompt.push('\n');
                }
            }
        }

        prompt.push_str(OUTPUT_CONTRACT);

        if let Some(feedback) = schema_error_feedback {
            prompt.push_str(
                "\n\n## Your previous reply was rejected\nFix exactly this and reply again with \
                 one JSON object and nothing else:\n",
            );
            prompt.push_str(feedback);
            prompt.push('\n');
        }

        Ok(prompt)
    }

    /// Spawns one `agy` as the leader of a fresh process group, inside `working_dir`.
    fn spawn(&self, arguments: &[String], working_dir: &Path) -> Result<AgyChild, BackendError> {
        let mut command = tokio::process::Command::new(&self.config.binary);
        command
            .args(arguments)
            .current_dir(working_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A dedicated process group is what makes the timeout kill hit descendants too.
        #[cfg(unix)]
        command.process_group(0);

        let inner = command.spawn().map_err(|error| {
            BackendError::Transport(format!(
                "could not spawn `{}`: {error}; set {BINARY_ENV} to an authenticated agy CLI",
                self.config.binary.display()
            ))
        })?;
        // The leader's pid is the group id, because the child was spawned with `process_group(0)`.
        #[cfg(unix)]
        let group_id = inner.id();
        #[cfg(not(unix))]
        let group_id = None;
        Ok(AgyChild { inner, group_id })
    }
}

#[async_trait]
impl SolutionBackend for AgyCliBackend {
    async fn generate_proposal(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        let prompt = self.prompt(input, schema_error_feedback)?;
        let arguments = self.arguments(&prompt);

        // The isolation boundary: a directory this call creates, empties, and deletes.
        let arena = tempfile::tempdir().map_err(|error| {
            BackendError::Transport(format!(
                "could not create the isolated agy working directory: {error}"
            ))
        })?;
        let mut child = self.spawn(&arguments, arena.path())?;

        let stdout_pipe = child.inner.stdout.take().ok_or_else(|| {
            BackendError::Transport("agy was spawned without a stdout pipe".to_string())
        })?;
        let stderr_pipe = child.inner.stderr.take().ok_or_else(|| {
            BackendError::Transport("agy was spawned without a stderr pipe".to_string())
        })?;
        // The readers are owned by an RAII guard, so abandoning the call aborts them instead of
        // leaving two tasks parked on pipes nobody will close.
        let mut readers = ReaderTasks::new(vec![
            tokio::spawn(read_capped(stdout_pipe, MAX_STDOUT_BYTES)),
            tokio::spawn(read_capped(stderr_pipe, MAX_STDERR_BYTES)),
        ]);

        let status = match tokio::time::timeout(self.config.timeout, child.inner.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                child.kill_group_and_reap().await;
                return Err(BackendError::Transport(format!(
                    "waiting for `{}` failed: {error}",
                    self.config.binary.display()
                )));
            }
            Err(_elapsed) => {
                // SIGKILL the whole group, then reap the leader: a killed-but-unwaited child is a
                // zombie, and a print timeout must not leave one behind.
                child.kill_group_and_reap().await;
                return Err(BackendError::Transport(format!(
                    "`{}` exceeded the {}s print timeout; its process group was killed and reaped",
                    self.config.binary.display(),
                    self.config.timeout.as_secs_f64()
                )));
            }
        };
        // Even a successful exit may leave a helper in the group; the guard is what makes "no
        // orphaned descendant" true of every path, not only the timeout one.
        child.kill_group();

        let stdout = readers.finish(0, "stdout").await?;
        let stderr = readers.finish(1, "stderr").await?;
        let stderr_text = String::from_utf8_lossy(&stderr.bytes).into_owned();

        if !status.success() {
            return Err(BackendError::Failed(format!(
                "the agy CLI exited with {status}; stderr: {}",
                excerpt(&stderr_text)
            )));
        }
        if stdout.truncated {
            return Err(BackendError::Failed(format!(
                "the agy CLI wrote more than the {} MiB stdout cap; the reply is refused rather \
                 than buffered without bound; stderr: {}",
                MAX_STDOUT_BYTES / (1024 * 1024),
                excerpt(&stderr_text)
            )));
        }

        let stdout_text = String::from_utf8_lossy(&stdout.bytes);
        let proposal = strip_code_fence(&stdout_text);
        if proposal.is_empty() {
            return Err(BackendError::Failed(format!(
                "the agy CLI exited successfully but printed no proposal; stderr: {}",
                excerpt(&stderr_text)
            )));
        }

        Ok(stamp_solution_mcp_source(proposal))
    }
}

/// Stamps `"source": "solution_mcp"` onto a bare JSON object that omitted the provenance tag.
///
/// `--json-schema` receives [`panel_protocol::proposal_body_schema_json`], which describes
/// `ProposalBody` without a `source` property: a real `agy --print --json-schema` run with
/// structured-output decoding therefore emits a bare `ProposalBody`. Stamping the server's own
/// provenance here satisfies [`crate::backend::ValidatingBackendWrapper`] without contradicting
/// `--json-schema`, while leaving malformed JSON and any explicit foreign `source` (such as
/// `"worker"`) untouched so the wrapper still rejects them.
fn stamp_solution_mcp_source(raw: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    if let Some(object) = value.as_object_mut() {
        if !object.contains_key("source") {
            object.insert(
                "source".to_string(),
                serde_json::Value::String("solution_mcp".to_string()),
            );
            if let Ok(stamped) = serde_json::to_string(&value) {
                return stamped;
            }
        }
    }
    raw.to_string()
}

/// The role, the anti-anchoring rules and the blind-input framing of every prompt.
const ROLE_AND_RULES: &str = "\
You are the independent, blind architecture solver for one software requirement.

You have not seen the repository, its history, or any other proposal, and none will ever be shown \
to you. Reason only from the two documents below and state plainly, in `assumptions`, every premise \
you had to guess.

Rules:
1. Propose one coherent solution that satisfies the goal inside the constraints you were given.
2. Ground every claim you can in `SanitizedRepoFacts.public_contracts`; never invent a file, type or \
   signature that is not in the facts.
3. `assumptions` is mandatory and must be non-empty. Classify each premise as `verified_in_repo` \
   (directly supported by `public_contracts`) or `inferred` (an extrapolation about dependencies, \
   capabilities or behaviour) so the caller can verify it against the real code later.
4. Keep the proposal implementable by a small team: name the modules you would touch and the risks \
   you would mitigate.";

/// The output contract: one JSON object, no prose, no fence.
const OUTPUT_CONTRACT: &str = "\n\
## Output contract
Reply with one JSON object and nothing else: no prose before or after it, and no markdown code \
fence. The object must satisfy the `ProposalBody` JSON Schema passed to you via `--json-schema`. \
Every required field is present; `assumptions` is never empty.
";

/// The `ProposalBody` schema string, rendered once and then shared by every invocation.
fn proposal_body_schema() -> &'static str {
    static SCHEMA: OnceLock<String> = OnceLock::new();
    SCHEMA.get_or_init(panel_protocol::proposal_body_schema_json)
}

/// Serializes one blind input document for the prompt.
fn encode<T: serde::Serialize>(value: &T, what: &str) -> Result<String, BackendError> {
    serde_json::to_string_pretty(value)
        .map_err(|error| BackendError::Transport(format!("could not encode {what}: {error}")))
}

/// A spawned `agy` plus the RAII guard over its process group.
///
/// Dropping this kills the whole group and the leader, which is the path taken when the supervisor
/// future is cancelled (a dropped `tokio::time::timeout`, a shut-down job): a cancelled call must
/// leave no process behind, and `Drop` cannot wait, so the kill is signalled here and `tokio`'s
/// driver reaps the orphan.
struct AgyChild {
    inner: Child,
    group_id: Option<u32>,
}

impl AgyChild {
    /// SIGKILLs the group, disarming the guard so `Drop` cannot signal a recycled group id.
    fn kill_group(&mut self) {
        if let Some(group_id) = self.group_id.take() {
            terminate_process_group(group_id);
        }
    }

    /// Kills the group *and* reaps the leader, so nothing is left as a zombie.
    async fn kill_group_and_reap(&mut self) {
        self.kill_group();
        let _ = self.inner.start_kill();
        let _ = self.inner.wait().await;
    }
}

impl Drop for AgyChild {
    fn drop(&mut self) {
        self.kill_group();
        let _ = self.inner.start_kill();
    }
}

/// One pipe's contents, read under a byte cap.
struct Capped {
    bytes: Vec<u8>,
    /// Whether the cap was hit, i.e. the CLI wrote more than the cap allows.
    truncated: bool,
}

/// The two pipe reader tasks of one call, aborted together if the call is abandoned.
struct ReaderTasks {
    handles: Vec<JoinHandle<std::io::Result<Capped>>>,
}

impl ReaderTasks {
    fn new(handles: Vec<JoinHandle<std::io::Result<Capped>>>) -> Self {
        Self { handles }
    }

    /// Awaits one reader, giving up (and saying so) if a descendant is holding the pipe open.
    async fn finish(&mut self, index: usize, pipe: &str) -> Result<Capped, BackendError> {
        match tokio::time::timeout(STDIO_GRACE, &mut self.handles[index]).await {
            Ok(Ok(Ok(capped))) => Ok(capped),
            Ok(Ok(Err(error))) => Err(BackendError::Transport(format!(
                "could not read the agy CLI's {pipe}: {error}"
            ))),
            Ok(Err(error)) => Err(BackendError::Transport(format!(
                "the agy CLI's {pipe} reader failed: {error}"
            ))),
            Err(_elapsed) => Err(BackendError::Transport(format!(
                "the agy CLI's {pipe} stayed open for {}s after it exited; a descendant is holding \
                 it",
                STDIO_GRACE.as_secs()
            ))),
        }
    }
}

impl Drop for ReaderTasks {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

/// Reads a pipe to EOF, keeping at most `limit` bytes and reporting whether it hit the cap.
///
/// The pipe is drained all the way to EOF even once the cap is reached: stopping there would leave
/// the child blocked writing into a full pipe, so the cap bounds what is *buffered*, not what is
/// read.
async fn read_capped<R>(mut pipe: R, limit: usize) -> std::io::Result<Capped>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if bytes.len() >= limit {
            truncated = true;
            continue;
        }
        let keep = (limit - bytes.len()).min(read);
        bytes.extend_from_slice(&chunk[..keep]);
        if keep < read {
            truncated = true;
        }
    }
    Ok(Capped { bytes, truncated })
}

/// Unwraps a markdown code fence a model wrapped around its JSON.
///
/// A fenced reply is a formatting slip, not a schema violation, so the fence is removed here rather
/// than spending the single repair attempt on it. Text without a fence is returned trimmed.
fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let Some(newline) = rest.find('\n') else {
        return trimmed;
    };
    let body = &rest[newline + 1..];
    match body.trim_end().strip_suffix("```") {
        Some(inner) => inner.trim(),
        None => trimmed,
    }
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
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use panel_protocol::ProposalBody;

    use super::*;
    use crate::backend::{
        mock_proposal_body, validate_output, McpProposal, ProposalSource, ValidatingBackendWrapper,
    };
    use crate::support::{sample_input, sample_proposal};
    use crate::{McpSolutionInput, RefinementContext};

    /// The stdout of a well-behaved `agy`: one source-tagged proposal document.
    fn valid_reply() -> String {
        serde_json::to_string(&McpProposal {
            source: ProposalSource::SolutionMcp,
            body: sample_proposal(),
        })
        .expect("a proposal always serializes")
    }

    /// Serializes one test with the others in this module.
    ///
    /// Every stub here is an *executable script*, and `Command`'s fork can inherit a sibling test's
    /// still-open write handle for its own stub; the sibling's `exec` then fails with `ETXTBSY`
    /// ("Text file busy"). Holding one lock for the whole test removes the window instead of
    /// retrying around it. It is a `tokio` mutex because the guard is deliberately held across the
    /// awaits that spawn the subprocesses.
    async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        LOCK.lock().await
    }

    /// A directory holding one stub `agy` and the files it records, so a test can inspect one call.
    struct Stub {
        dir: tempfile::TempDir,
    }

    impl Stub {
        /// A stub that answers `reply` on stdout and records its argv, `cwd` and directory listing.
        ///
        /// `replies` is consulted before `reply`, one entry per call (`1`-based), which is what the
        /// repair-loop and timeout stubs need.
        fn new(reply: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join("reply"), reply).expect("write reply");
            Self { dir }
        }

        /// Adds a per-call reply override: call `call` answers `reply` instead.
        fn with_reply_for(self, call: usize, reply: &str) -> Self {
            std::fs::write(self.dir.path().join(format!("reply.{call}")), reply)
                .expect("write reply");
            self
        }

        /// Adds a per-call script body, replacing the whole answer for call `call`.
        fn with_script_for(self, call: usize, script: &str) -> Stub {
            std::fs::write(self.dir.path().join(format!("script.{call}")), script)
                .expect("write script");
            self
        }

        /// The executable `agy` this stub provides.
        fn binary(&self) -> PathBuf {
            let path = self.dir.path().join("agy");
            let dir = self.dir.path().display().to_string();
            let script = format!(
                "#!/bin/sh\n\
                 out='{dir}'\n\
                 n=$(cat \"$out/count\" 2>/dev/null || echo 0)\n\
                 n=$((n+1))\n\
                 echo \"$n\" > \"$out/count\"\n\
                 printf '%s\\0' \"$@\" > \"$out/argv.$n\"\n\
                 pwd > \"$out/cwd.$n\"\n\
                 ls -A > \"$out/entries.$n\"\n\
                 if [ -f \"$out/script.$n\" ]; then\n\
                   . \"$out/script.$n\"\n\
                 elif [ -f \"$out/reply.$n\" ]; then\n\
                   cat \"$out/reply.$n\"\n\
                 else\n\
                   cat \"$out/reply\"\n\
                 fi\n"
            );
            std::fs::write(&path, script).expect("write stub");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make the stub executable");
            path
        }

        /// A backend configured to run this stub.
        fn backend(&self, timeout: Duration) -> AgyCliBackend {
            AgyCliBackend::new(AgyCliConfig {
                binary: self.binary(),
                project: DEFAULT_PROJECT.to_string(),
                model: None,
                effort: None,
                timeout,
            })
        }

        /// How many invocations the stub has served.
        fn calls(&self) -> usize {
            std::fs::read_to_string(self.dir.path().join("count"))
                .ok()
                .and_then(|raw| raw.trim().parse().ok())
                .unwrap_or(0)
        }

        /// The recorded argument vector of call `call` (`1`-based).
        fn argv(&self, call: usize) -> Vec<String> {
            let raw = std::fs::read(self.dir.path().join(format!("argv.{call}")))
                .expect("the stub recorded its argv");
            raw.split(|byte| *byte == 0)
                .filter(|chunk| !chunk.is_empty())
                .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
                .collect()
        }

        /// The last argument, which is the prompt.
        fn prompt(&self, call: usize) -> String {
            self.argv(call).pop().expect("the prompt is always last")
        }

        /// The working directory the stub ran in.
        fn cwd(&self, call: usize) -> PathBuf {
            let raw = std::fs::read_to_string(self.dir.path().join(format!("cwd.{call}")))
                .expect("the stub recorded its cwd");
            PathBuf::from(raw.trim())
        }

        /// What the working directory contained when the stub started.
        fn entries(&self, call: usize) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join(format!("entries.{call}")))
                .expect("the stub recorded its directory listing")
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    fn sample_refinement() -> McpSolutionInput {
        McpSolutionInput {
            refinement_context: Some(RefinementContext {
                previous_proposal: sample_proposal(),
                human_feedback: "keep the SQLite WAL, drop the second connection pool".to_string(),
                conflict_constraints: vec![
                    "<REPO_ROOT>/crates/panel-hub/src/db.rs:12 has one pool".to_string(),
                ],
            }),
            ..sample_input()
        }
    }

    #[test]
    fn the_shipped_configuration_isolates_the_project_and_the_binary() {
        let config = AgyCliConfig::from_env(|_| None, Duration::from_secs(90));

        assert_eq!(config.binary, PathBuf::from(DEFAULT_BINARY));
        assert_eq!(config.project, "panel-solution-mcp");
        assert_eq!(config.model, None);
        assert_eq!(config.effort, None);
        assert_eq!(config.timeout, Duration::from_secs(90));
    }

    #[test]
    fn the_environment_overrides_every_configurable_and_ignores_empty_values() {
        let config = AgyCliConfig::from_env(
            |name| match name {
                BINARY_ENV => Some("/opt/agy/agy".to_string()),
                PROJECT_ENV => Some("panel-blind".to_string()),
                MODEL_ENV => Some("gemini-3-pro".to_string()),
                EFFORT_ENV => Some("high".to_string()),
                _ => None,
            },
            Duration::from_secs(30),
        );

        assert_eq!(config.binary, PathBuf::from("/opt/agy/agy"));
        assert_eq!(config.project, "panel-blind");
        assert_eq!(config.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(config.effort.as_deref(), Some("high"));

        let blank = AgyCliConfig::from_env(|_| Some(String::new()), Duration::from_secs(30));
        assert_eq!(blank.binary, PathBuf::from(DEFAULT_BINARY));
        assert_eq!(blank.project, "panel-solution-mcp");
        assert_eq!(blank.model, None);
    }

    #[test]
    fn the_argument_vector_is_the_fixed_flag_list_with_the_prompt_last() {
        let backend = AgyCliBackend::from_env(|_| None, Duration::from_secs(180));

        let args = backend.arguments("THE PROMPT");

        assert_eq!(
            args,
            vec![
                "--print".to_string(),
                "--mode".to_string(),
                "plan".to_string(),
                "--disable-slash-commands".to_string(),
                "--output-format".to_string(),
                "text".to_string(),
                "--json-schema".to_string(),
                panel_protocol::proposal_body_schema_json(),
                "--project".to_string(),
                "panel-solution-mcp".to_string(),
                "--print-timeout".to_string(),
                "180s".to_string(),
                "THE PROMPT".to_string(),
            ]
        );
    }

    #[test]
    fn model_and_effort_are_passed_only_when_configured() {
        let backend = AgyCliBackend::new(AgyCliConfig {
            binary: PathBuf::from("agy"),
            project: DEFAULT_PROJECT.to_string(),
            model: Some("gemini-3-pro".to_string()),
            effort: Some("high".to_string()),
            timeout: Duration::from_secs(60),
        });

        let args = backend.arguments("p");

        assert!(args
            .windows(2)
            .any(|pair| pair == ["--model", "gemini-3-pro"]));
        assert!(args.windows(2).any(|pair| pair == ["--effort", "high"]));
        assert_eq!(args.last().map(String::as_str), Some("p"));
    }

    #[test]
    fn no_history_flag_is_ever_passed() {
        let backend = AgyCliBackend::from_env(|_| None, Duration::from_secs(60));
        let args = backend.arguments("p");

        for forbidden in [
            "--continue",
            "-c",
            "--conversation",
            "--resume",
            "--session",
            "--history",
        ] {
            assert!(
                !args.iter().any(|arg| arg == forbidden),
                "`{forbidden}` would carry chat history into a blind call: {args:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_cli_is_invoked_with_the_fixed_flags_and_runs_in_an_empty_temp_directory() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply());
        let backend = stub.backend(Duration::from_secs(30));

        let raw = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the stub answers");

        assert_eq!(
            strip_code_fence(&raw),
            valid_reply(),
            "the CLI's stdout is the proposal"
        );

        let argv = stub.argv(1);
        assert_eq!(&argv[..3], ["--print", "--mode", "plan"]);
        assert_eq!(argv[3], "--disable-slash-commands");
        assert_eq!(&argv[4..6], ["--output-format", "text"]);
        assert_eq!(argv[6], "--json-schema");
        assert_eq!(
            argv[7],
            panel_protocol::proposal_body_schema_json(),
            "the CLI validates against the same Rust type as everything else"
        );
        assert_eq!(&argv[8..10], ["--project", "panel-solution-mcp"]);
        assert_eq!(argv[10], "--print-timeout");
        assert_eq!(argv[11], "30s");
        for forbidden in ["--continue", "--conversation", "--resume"] {
            assert!(
                !argv.iter().any(|arg| arg == forbidden),
                "a fresh single-turn session never resumes: {argv:?}"
            );
        }

        let cwd = stub.cwd(1);
        assert_eq!(
            cwd.parent().map(|parent| parent.canonicalize().ok()),
            Some(std::env::temp_dir().canonicalize().ok()),
            "the isolated directory is a fresh temp dir, not the crate: {}",
            cwd.display()
        );
        assert!(
            stub.entries(1).is_empty(),
            "the working directory starts empty: {:?}",
            stub.entries(1)
        );
        assert_ne!(
            cwd,
            PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            "the model never runs inside the repository"
        );
    }

    #[tokio::test]
    async fn every_invocation_gets_its_own_directory_so_no_state_carries_over() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply());
        let backend = stub.backend(Duration::from_secs(30));

        backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("first call");
        backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("second call");

        assert_eq!(stub.calls(), 2);
        assert_ne!(
            stub.cwd(1),
            stub.cwd(2),
            "each call starts from a brand-new empty directory"
        );
    }

    #[tokio::test]
    async fn the_prompt_carries_the_blind_inputs_and_no_peer_proposal() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply());
        let backend = stub.backend(Duration::from_secs(30));

        backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the stub answers");

        let prompt = stub.prompt(1);
        assert!(prompt.contains("RequirementBrief"), "{prompt}");
        assert!(prompt.contains("SanitizedRepoFacts"), "{prompt}");
        assert!(
            prompt.contains("generate a blind proposal from sanitized facts"),
            "the brief's goal reaches the prompt: {prompt}"
        );
        assert!(
            prompt.contains("pub struct SubmitSolutionArgs"),
            "the sanitized public contracts reach the prompt: {prompt}"
        );
        assert!(
            prompt.contains("verified_in_repo") && prompt.contains("inferred"),
            "the prompt demands classified assumptions: {prompt}"
        );
        assert!(
            prompt.contains("--json-schema") && prompt.contains("assumptions"),
            "the prompt points the model at the ProposalBody schema and non-empty assumptions: {prompt}"
        );
        for forbidden in ["worker_proposal", "WorkerProposal", "synthesized_proposal"] {
            assert!(
                !prompt.contains(forbidden),
                "the blind prompt carries no peer proposal: found `{forbidden}`"
            );
        }
        assert!(
            !prompt.contains("keep the SQLite WAL"),
            "a blind round carries no refinement context"
        );
    }

    #[tokio::test]
    async fn the_prompt_carries_clarified_constraints_without_worker_proposal() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply());
        let backend = stub.backend(Duration::from_secs(30));

        let mut input = sample_input();
        input.clarified_constraints = vec![
            "[Round 1] Q: Keep Cancelled terminal? -> A: Yes".to_string(),
            "Commander note: Use per-project default_target_branch".to_string(),
        ];

        backend
            .generate_proposal(&input, None)
            .await
            .expect("the stub answers");

        let prompt = stub.prompt(1);
        assert!(prompt.contains("Clarified constraints"), "{prompt}");
        assert!(
            prompt.contains("[Round 1] Q: Keep Cancelled terminal? -> A: Yes"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Commander note: Use per-project default_target_branch"),
            "{prompt}"
        );
        for forbidden in ["worker_proposal", "WorkerProposal", "synthesized_proposal"] {
            assert!(
                !prompt.contains(forbidden),
                "the blind prompt carries no peer proposal: found `{forbidden}`"
            );
        }
    }

    #[tokio::test]
    async fn a_refinement_round_carries_the_previous_proposal_and_the_feedback() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply());
        let backend = stub.backend(Duration::from_secs(30));

        backend
            .generate_proposal(&sample_refinement(), None)
            .await
            .expect("the stub answers");

        let prompt = stub.prompt(1);
        assert!(
            prompt.contains("keep the SQLite WAL, drop the second connection pool"),
            "the Commander's feedback reaches the round: {prompt}"
        );
        assert!(
            prompt.contains("<REPO_ROOT>/crates/panel-hub/src/db.rs:12 has one pool"),
            "the conflict constraints reach the round: {prompt}"
        );
        assert!(
            prompt.contains(&sample_proposal().understanding),
            "the previous proposal is the round's starting point: {prompt}"
        );
    }

    #[tokio::test]
    async fn a_markdown_fenced_reply_is_unwrapped_before_validation() {
        let _serial = serial().await;
        let body = serde_json::to_string(&McpProposal {
            source: ProposalSource::SolutionMcp,
            body: mock_proposal_body(),
        })
        .expect("serializes");
        let stub = Stub::new(&format!("```json\n{body}\n```\n"));
        let backend = stub.backend(Duration::from_secs(30));

        let raw = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the stub answers");

        assert_eq!(raw, body, "the fence is stripped, the JSON is kept");
        validate_output(&raw).expect("a fenced reply is a formatting slip, not a schema failure");
    }

    #[tokio::test]
    async fn a_bare_proposal_body_matching_json_schema_is_accepted_without_a_source_field() {
        let _serial = serial().await;
        // Real `agy --print --json-schema <ProposalBody>` emits a bare `ProposalBody` with no
        // `source` property; `AgyCliBackend` must stamp `"source": "solution_mcp"` so
        // `ValidatingBackendWrapper` accepts it on the first attempt.
        let bare = serde_json::to_string(&sample_proposal()).expect("serializes");
        assert!(!bare.contains("\"source\""));
        let stub = Stub::new(&bare);
        let wrapper = ValidatingBackendWrapper::new(stub.backend(Duration::from_secs(30)));

        let raw = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect("a bare ProposalBody conforming to --json-schema succeeds");

        let body: ProposalBody = serde_json::from_str(&raw).expect("valid ProposalBody");
        assert_eq!(body, sample_proposal());
        assert_eq!(
            stub.calls(),
            1,
            "accepted on the first attempt without retry"
        );
    }

    #[tokio::test]
    async fn an_explicit_foreign_source_tag_is_still_rejected() {
        let _serial = serial().await;
        let foreign = serde_json::to_string(&McpProposal {
            source: ProposalSource::Worker,
            body: sample_proposal(),
        })
        .expect("serializes");
        let stub = Stub::new(&foreign);
        let wrapper = ValidatingBackendWrapper::new(stub.backend(Duration::from_secs(30)));

        let error = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("an explicit foreign source must not be overwritten");
        assert!(
            error.to_string().contains("proposal.source"),
            "the wrapper still diagnoses the foreign provenance: {error}"
        );
    }

    #[tokio::test]
    async fn the_single_repair_retry_lets_agy_fix_a_rejected_reply() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply()).with_reply_for(
            1,
            "{\"source\": \"solution_mcp\", \"understanding\": \"a reply that",
        );
        let wrapper = ValidatingBackendWrapper::new(stub.backend(Duration::from_secs(30)));

        let raw = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the repaired reply is valid");

        let body: ProposalBody = serde_json::from_str(&raw).expect("a bare ProposalBody");
        assert_eq!(body, sample_proposal());
        assert_eq!(stub.calls(), 2, "exactly one repair attempt");

        let retry = stub.prompt(2);
        assert!(
            retry.contains("not valid JSON"),
            "the retry hands the model the exact diagnostic: {retry}"
        );
        assert!(
            !stub.prompt(1).contains("previous reply was rejected"),
            "the first attempt is a clean round"
        );
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group_and_reports_a_transport_failure() {
        let _serial = serial().await;
        use panel_process::{is_process_alive, wait_until_process_dead};

        let stub = Stub::new(&valid_reply()).with_script_for(
            1,
            "sleep 120 &\n\
             echo $! > \"$out/helper.pid\"\n\
             echo $$ > \"$out/leader.pid\"\n\
             sleep 120\n",
        );
        let backend = stub.backend(Duration::from_millis(700));

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("the hung CLI is abandoned at its print timeout");

        assert!(
            matches!(error, BackendError::Transport(_)),
            "a timeout is a transport failure: {error:?}"
        );
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("timeout") || diagnostic.contains("timed out"),
            "the diagnostic names the timeout: {diagnostic}"
        );

        let leader: u32 = std::fs::read_to_string(stub.dir.path().join("leader.pid"))
            .expect("the stub recorded its pid")
            .trim()
            .parse()
            .expect("a pid");
        let helper: u32 = std::fs::read_to_string(stub.dir.path().join("helper.pid"))
            .expect("the stub recorded its helper")
            .trim()
            .parse()
            .expect("a pid");
        for pid in [leader, helper] {
            assert!(
                wait_until_process_dead(pid, Duration::from_secs(10)),
                "pid {pid} outlived the process-group kill (alive: {})",
                is_process_alive(pid)
            );
        }
    }

    #[tokio::test]
    async fn a_cancelled_call_kills_the_process_group_it_spawned() {
        use panel_process::{is_process_alive, wait_until_process_dead};

        let _serial = serial().await;
        let stub = Stub::new(&valid_reply()).with_script_for(
            1,
            "sleep 120 &\n\
             echo $! > \"$out/helper.pid\"\n\
             echo $$ > \"$out/leader.pid\"\n\
             sleep 120\n",
        );
        // The backend's own timeout is far away: what abandons this call is the *caller* dropping
        // the future, which is the path a shut-down server or an aborted job takes.
        let backend = stub.backend(Duration::from_secs(600));

        let abandoned = tokio::time::timeout(
            Duration::from_millis(500),
            backend.generate_proposal(&sample_input(), None),
        )
        .await;
        assert!(abandoned.is_err(), "the outer future cancels the call");

        let leader: u32 = std::fs::read_to_string(stub.dir.path().join("leader.pid"))
            .expect("the stub recorded its pid")
            .trim()
            .parse()
            .expect("a pid");
        let helper: u32 = std::fs::read_to_string(stub.dir.path().join("helper.pid"))
            .expect("the stub recorded its helper")
            .trim()
            .parse()
            .expect("a pid");
        for pid in [leader, helper] {
            assert!(
                wait_until_process_dead(pid, Duration::from_secs(10)),
                "a cancelled call left pid {pid} running (alive: {})",
                is_process_alive(pid)
            );
        }
    }

    #[tokio::test]
    async fn an_oversized_stdout_is_refused_instead_of_buffered() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply()).with_script_for(
            1,
            &format!("head -c {} /dev/zero\n", MAX_STDOUT_BYTES + 1024 * 1024),
        );
        let backend = stub.backend(Duration::from_secs(30));

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("a runaway CLI is refused");

        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("stdout") && diagnostic.contains("MiB"),
            "the diagnostic states the byte cap: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn an_oversized_stderr_is_truncated_and_still_reported() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply()).with_script_for(
            1,
            "head -c 2097152 /dev/zero | tr '\\0' 'x' >&2\n\
             echo 'the model refused the brief' >&2\n\
             exit 3\n",
        );
        let backend = stub.backend(Duration::from_secs(30));

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("a non-zero exit is a failure");

        assert!(
            matches!(error, BackendError::Failed(_)),
            "an exited CLI is a backend failure, not a transport one: {error:?}"
        );
        let diagnostic = error.to_string();
        assert!(
            diagnostic.chars().count() < 4_000,
            "the diagnostic quotes an excerpt, not the whole stream: {} chars",
            diagnostic.chars().count()
        );
        assert!(
            diagnostic.contains('3'),
            "the exit status is named: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn a_non_zero_exit_reports_its_stderr() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply()).with_script_for(
            1,
            "echo 'agy: not authenticated; run agy login' >&2\n\
             exit 17\n",
        );
        let backend = stub.backend(Duration::from_secs(30));

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("a non-zero exit is a failure");

        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("agy: not authenticated; run agy login"),
            "the CLI's stderr is quoted back: {diagnostic}"
        );
        assert!(diagnostic.contains("17"), "the exit status: {diagnostic}");
    }

    #[tokio::test]
    async fn an_empty_stdout_is_a_backend_failure_that_quotes_stderr() {
        let _serial = serial().await;
        let stub = Stub::new("").with_script_for(1, "echo 'no proposal for you' >&2\n");
        let backend = stub.backend(Duration::from_secs(30));

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("an empty reply is not a proposal");

        let diagnostic = error.to_string();
        assert!(diagnostic.contains("no proposal for you"), "{diagnostic}");
    }

    #[tokio::test]
    async fn a_missing_agy_binary_is_a_transport_failure() {
        let _serial = serial().await;
        let backend = AgyCliBackend::new(AgyCliConfig {
            binary: PathBuf::from("/nonexistent/agy"),
            project: DEFAULT_PROJECT.to_string(),
            model: None,
            effort: None,
            timeout: Duration::from_secs(5),
        });

        let error = backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("there is nothing to spawn");

        assert!(
            matches!(error, BackendError::Transport(_)),
            "an unspawnable CLI is a transport failure: {error:?}"
        );
        assert!(
            error.to_string().contains(BINARY_ENV),
            "the diagnostic names the variable that would fix it: {error}"
        );
    }

    #[tokio::test]
    async fn the_prompt_never_leaks_the_credential_or_the_host_environment() {
        let _serial = serial().await;
        let stub = Stub::new(&valid_reply());
        let backend = stub.backend(Duration::from_secs(30));

        backend
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the stub answers");

        let prompt = stub.prompt(1);
        assert!(
            !prompt.contains("SOLUTION_MCP_AGY"),
            "server configuration stays off the wire: {prompt}"
        );
        assert!(
            !prompt.contains(env!("CARGO_MANIFEST_DIR")),
            "the host layout is never disclosed: {prompt}"
        );
    }

    #[test]
    fn a_fenced_reply_is_unwrapped_and_a_plain_one_is_trimmed() {
        assert_eq!(strip_code_fence("  {\"a\":1}\n"), "{\"a\":1}");
        assert_eq!(strip_code_fence("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(strip_code_fence("```\n{\"a\":1}\n```\n"), "{\"a\":1}");
        assert_eq!(
            strip_code_fence("```json\n{\"a\":1}"),
            "```json\n{\"a\":1}",
            "an unterminated fence is left for the validating wrapper to reject"
        );
    }

    #[test]
    fn the_repair_prompt_carries_the_diagnostic_and_the_first_one_does_not() {
        let backend = AgyCliBackend::from_env(|_| None, Duration::from_secs(30));

        let repaired = backend
            .prompt(
                &sample_input(),
                Some("proposal.assumptions must not be empty"),
            )
            .expect("the prompt is encodable");
        assert!(repaired.contains("proposal.assumptions must not be empty"));
        assert!(repaired.contains("previous reply was rejected"));

        let first = backend
            .prompt(&sample_input(), None)
            .expect("the prompt is encodable");
        assert!(!first.contains("previous reply was rejected"));
        assert!(first.contains("verified_in_repo") && first.contains("inferred"));
    }

    #[test]
    fn an_input_that_cannot_be_encoded_is_a_transport_failure_and_not_a_repair_attempt() {
        // Every field of the blind input is a plain owned type, so this can only fail on an
        // internal encoding error; the test pins that such an error is a transport failure, which
        // the wrapper never retries, rather than a schema refusal that would burn the repair.
        use std::collections::BTreeMap;

        let unencodable: BTreeMap<(u8, u8), u8> = BTreeMap::from([((1, 2), 3)]);
        let error = encode(&unencodable, "an unencodable document").expect_err("tuple keys");
        assert!(matches!(error, BackendError::Transport(_)), "{error:?}");

        let backend = AgyCliBackend::from_env(|_| None, Duration::from_secs(30));
        assert!(backend.prompt(&sample_input(), None).is_ok());
    }
}
