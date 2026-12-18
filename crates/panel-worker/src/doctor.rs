//! Deterministic project and workstation health inspection engine (`ADR-0022`).
//!
//! Shared by:
//! * `BaselineScanner` (cloud-initiated `POST /api/v1/projects/{project_id}/inspect` and automatic
//!   baseline refreshes), populating `RepoBaselineFacts.health_findings`.
//! * `panel-worker doctor` CLI for local developer workstation checks.
//!
//! All checks are 100% deterministic (zero LLM calls) and never open `AttentionCard` items.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use panel_protocol::{HealthSeverity, ProjectHealthCode, ProjectHealthFinding};
use regex::Regex;

use crate::sandbox::{SandboxMode, SandboxProbeStatus};
use crate::sanitizer::REPO_ROOT_PLACEHOLDER;
use crate::worktree_mgr::detect_wsl_mnt_path;

/// Maximum line count before `AGENTS.md` / `CLAUDE.md` triggers `AgentsDocBloat`.
pub const MAX_AGENTS_DOC_LINES: usize = 300;
/// Maximum byte size before `AGENTS.md` / `CLAUDE.md` triggers `AgentsDocBloat`.
pub const MAX_AGENTS_DOC_BYTES: usize = 12 * 1024;

static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]+\]\(([^)\s]+)\)").expect("valid md link regex"));
static BACKTICK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`\n]+)`").expect("valid backtick regex"));

/// Configuration for running deterministic project & workstation health checks.
#[derive(Debug, Clone)]
pub struct DoctorConfig {
    /// Repository root (`<REPO_ROOT>`).
    pub repo_root: PathBuf,
    /// Optional Worker `worktrees_dir` to check for WSL `/mnt/<drive>` 9P mounts.
    pub worktrees_dir: Option<PathBuf>,
    /// Configured `global_acceptance_cmds` for this project.
    pub acceptance_cmds: Vec<String>,
    /// Configured Landlock sandbox mode.
    pub sandbox_mode: SandboxMode,
    /// Optional pre-computed Landlock probe (tests inject simulated probes here).
    pub sandbox_probe: Option<SandboxProbeStatus>,
    /// Optional `pi` binary path to verify executability.
    pub pi_binary_path: Option<PathBuf>,
    /// Optional Git commit SHA (`refs/heads/<target_branch>` or `HEAD`). When `Some`, reads
    /// `AGENTS.md`/`CLAUDE.md` and the repository file tree from that commit rather than dirty
    /// working-tree state.
    pub commit_sha: Option<String>,
}

impl DoctorConfig {
    /// Create a default configuration for `repo_root`.
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            worktrees_dir: None,
            acceptance_cmds: Vec::new(),
            sandbox_mode: SandboxMode::Auto,
            sandbox_probe: None,
            pi_binary_path: None,
            commit_sha: None,
        }
    }
}

/// Run all deterministic project and workstation health checks.
pub fn inspect_project_health(cfg: &DoctorConfig) -> Vec<ProjectHealthFinding> {
    let mut findings = Vec::new();
    let repo_files = collect_repo_files(&cfg.repo_root, cfg.commit_sha.as_deref());

    // 1 & 2: `AGENTS.md` / `CLAUDE.md` bloat and broken relative link checks.
    for doc_name in ["AGENTS.md", "CLAUDE.md"] {
        if let Some(content) = read_repo_doc(&cfg.repo_root, cfg.commit_sha.as_deref(), doc_name) {
            check_doc_bloat(doc_name, &content, &mut findings);
            check_doc_links(
                &cfg.repo_root,
                doc_name,
                &content,
                &repo_files,
                &mut findings,
            );
        }
    }

    // 3: Missing `global_acceptance_cmds`.
    if cfg.acceptance_cmds.iter().all(|cmd| cmd.trim().is_empty()) {
        findings.push(ProjectHealthFinding {
            code: ProjectHealthCode::MissingAcceptanceCmds,
            severity: HealthSeverity::Warning,
            summary: "No global_acceptance_cmds configured for this project".to_string(),
            detail: Some(
                "Configure `acceptance_cmds` in worker.toml so Stage 3 Acceptance Self-Repair can verify the integration branch before Stage 4.".to_string(),
            ),
            path: None,
        });
    }

    // 4a: Landlock sandbox readiness.
    if cfg.sandbox_mode != SandboxMode::Off {
        let probe = cfg
            .sandbox_probe
            .clone()
            .unwrap_or_else(SandboxProbeStatus::probe);
        if !probe.supported {
            findings.push(ProjectHealthFinding {
                code: ProjectHealthCode::SandboxDegraded,
                severity: HealthSeverity::Warning,
                summary: "Linux Landlock sandbox is unavailable; running in degraded mode"
                    .to_string(),
                detail: Some(probe.detail),
                path: None,
            });
        }
    }

    // 4b: `pi` binary availability.
    if let Some(pi_path) = &cfg.pi_binary_path {
        if !is_executable_binary(pi_path) {
            findings.push(ProjectHealthFinding {
                code: ProjectHealthCode::PiBinaryUnavailable,
                severity: HealthSeverity::Warning,
                summary: "Configured `pi` binary is missing or not executable".to_string(),
                detail: Some(
                    "Install `@mariozechner/pi-coding-agent` or set `pi_binary` / `PANEL_PI_BINARY` to a valid executable.".to_string(),
                ),
                path: Some(pi_path.display().to_string()),
            });
        }
    }

    // 4c: WSL `/mnt/<drive>` 9P slow mount check.
    if let Some(warning) = detect_wsl_mnt_path(&cfg.repo_root) {
        findings.push(ProjectHealthFinding {
            code: ProjectHealthCode::Wsl9pSlowMount,
            severity: HealthSeverity::Warning,
            summary: format!(
                "Repository resides on slow WSL 9P mount (/mnt/{})",
                warning.drive_letter
            ),
            detail: Some(
                "Move the repository to the native Linux ext4 filesystem (e.g. ~/code) to avoid severe Git and build slowdowns.".to_string(),
            ),
            path: Some(REPO_ROOT_PLACEHOLDER.to_string()),
        });
    } else if let Some(worktrees_dir) = &cfg.worktrees_dir {
        if let Some(warning) = detect_wsl_mnt_path(worktrees_dir) {
            findings.push(ProjectHealthFinding {
                code: ProjectHealthCode::Wsl9pSlowMount,
                severity: HealthSeverity::Warning,
                summary: format!(
                    "Worktrees directory resides on slow WSL 9P mount (/mnt/{})",
                    warning.drive_letter
                ),
                detail: Some(
                    "Set `worktrees_dir` to a native Linux path such as `~/.panel/worktrees`."
                        .to_string(),
                ),
                path: None,
            });
        }
    }

    findings
}

/// Format findings as a human-readable terminal report.
pub fn format_doctor_report_text(findings: &[ProjectHealthFinding]) -> String {
    if findings.is_empty() {
        return "panel-worker doctor: all checks passed (0 findings).\n".to_string();
    }
    let mut out = format!("panel-worker doctor: {} finding(s):\n", findings.len());
    for f in findings {
        let sev = match f.severity {
            HealthSeverity::Info => "INFO",
            HealthSeverity::Warning => "WARN",
        };
        let code = serde_json::to_value(f.code)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_string());
        out.push_str(&format!("[{sev}] ({code}) {}", f.summary));
        if let Some(path) = &f.path {
            out.push_str(&format!(" [{path}]"));
        }
        out.push('\n');
        if let Some(detail) = &f.detail {
            out.push_str(&format!("       {detail}\n"));
        }
    }
    out
}

/// Format findings as pretty-printed JSON.
pub fn format_doctor_report_json(
    findings: &[ProjectHealthFinding],
) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(findings)
}

/// Check whether `path` refers to an existing executable file (or resolves on `PATH` when bare).
pub fn is_executable_binary(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    let resolved = if path.components().count() == 1 && !path.is_absolute() {
        find_on_path(path)
    } else {
        Some(path.to_path_buf())
    };
    let Some(target) = resolved else {
        return false;
    };
    let Ok(meta) = fs::metadata(&target) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_on_path(bin: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn check_doc_bloat(doc_name: &str, content: &str, findings: &mut Vec<ProjectHealthFinding>) {
    let line_count = content.lines().count();
    let byte_len = content.len();
    if line_count > MAX_AGENTS_DOC_LINES || byte_len > MAX_AGENTS_DOC_BYTES {
        findings.push(ProjectHealthFinding {
            code: ProjectHealthCode::AgentsDocBloat,
            severity: HealthSeverity::Warning,
            summary: format!(
                "{doc_name} is oversized ({line_count} lines, {byte_len} bytes; budget {MAX_AGENTS_DOC_LINES} lines / {MAX_AGENTS_DOC_BYTES} bytes)"
            ),
            detail: Some(
                "Keep root agent instructions concise and move module-specific details into linked docs/ files.".to_string(),
            ),
            path: Some(format!("{REPO_ROOT_PLACEHOLDER}/{doc_name}")),
        });
    }
}

fn check_doc_links(
    repo_root: &Path,
    doc_name: &str,
    content: &str,
    repo_files: &BTreeSet<String>,
    findings: &mut Vec<ProjectHealthFinding>,
) {
    let mut seen_broken = BTreeSet::new();
    let mut in_fence = false;

    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        for cap in MD_LINK_RE.captures_iter(line) {
            if let Some(target) = cap.get(1).map(|m| m.as_str()) {
                if let Some(norm) = normalize_relative_doc_ref(target, false) {
                    if !target_exists(repo_root, &norm, repo_files)
                        && seen_broken.insert(norm.clone())
                    {
                        findings.push(broken_link_finding(doc_name, &norm));
                    }
                }
            }
        }

        for cap in BACKTICK_RE.captures_iter(line) {
            if let Some(token) = cap.get(1).map(|m| m.as_str()) {
                if let Some(norm) = normalize_relative_doc_ref(token, true) {
                    if !target_exists(repo_root, &norm, repo_files)
                        && seen_broken.insert(norm.clone())
                    {
                        findings.push(broken_link_finding(doc_name, &norm));
                    }
                }
            }
        }
    }
}

fn broken_link_finding(doc_name: &str, target: &str) -> ProjectHealthFinding {
    ProjectHealthFinding {
        code: ProjectHealthCode::AgentsDocBrokenLink,
        severity: HealthSeverity::Warning,
        summary: format!("{doc_name} references missing path `{REPO_ROOT_PLACEHOLDER}/{target}`"),
        detail: Some(format!(
            "Update or remove the stale reference in {REPO_ROOT_PLACEHOLDER}/{doc_name}."
        )),
        path: Some(format!("{REPO_ROOT_PLACEHOLDER}/{target}")),
    }
}

fn normalize_relative_doc_ref(raw: &str, from_backtick: bool) -> Option<String> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with('#')
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.starts_with('$')
        || trimmed.starts_with('-')
    {
        return None;
    }
    if trimmed.contains('<')
        || trimmed.contains('>')
        || trimmed.contains('*')
        || trimmed.contains("NNNN")
        || trimmed.contains('{')
        || trimmed.contains('}')
        || trimmed.contains("...")
        || trimmed.contains('…')
    {
        return None;
    }

    let without_anchor = trimmed.split('#').next().unwrap_or(trimmed);
    let without_line = strip_line_suffix(without_anchor);
    let cleaned = without_line.trim_start_matches("./").trim_end_matches('/');
    if cleaned.is_empty() {
        return None;
    }

    if from_backtick {
        if cleaned.chars().any(char::is_whitespace)
            || cleaned.contains('=')
            || cleaned.contains('|')
            || cleaned.contains('&')
            || cleaned.contains(';')
            || cleaned.contains("::")
            || cleaned.contains('(')
        {
            return None;
        }
        let looks_like_path = cleaned.contains('/') || has_known_file_ext(cleaned);
        if !looks_like_path {
            return None;
        }
    }

    Some(cleaned.to_string())
}

fn strip_line_suffix(s: &str) -> &str {
    if let Some((prefix, suffix)) = s.rsplit_once(':') {
        if !prefix.is_empty()
            && !suffix.is_empty()
            && suffix.chars().all(|c| c.is_ascii_digit() || c == '-')
        {
            return prefix;
        }
    }
    s
}

fn has_known_file_ext(s: &str) -> bool {
    const EXTS: &[&str] = &[
        ".md", ".rs", ".ts", ".tsx", ".js", ".jsx", ".toml", ".json", ".sh", ".yml", ".yaml",
        ".sql",
    ];
    EXTS.iter().any(|ext| s.ends_with(ext))
}

fn target_exists(repo_root: &Path, norm: &str, repo_files: &BTreeSet<String>) -> bool {
    if repo_files.contains(norm) {
        return true;
    }
    let dir_prefix = format!("{norm}/");
    if repo_files.iter().any(|f| f.starts_with(&dir_prefix)) {
        return true;
    }
    // Fallback to disk check when no commit-scoped file set was collected.
    repo_files.is_empty() && repo_root.join(norm).exists()
}

fn read_repo_doc(repo_root: &Path, commit_sha: Option<&str>, doc_name: &str) -> Option<String> {
    if let Some(sha) = commit_sha {
        let spec = format!("{sha}:{doc_name}");
        if let Ok(output) = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["show", &spec])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
        {
            if output.status.success() {
                return Some(String::from_utf8_lossy(&output.stdout).into_owned());
            }
        }
    }
    fs::read_to_string(repo_root.join(doc_name)).ok()
}

fn collect_repo_files(repo_root: &Path, commit_sha: Option<&str>) -> BTreeSet<String> {
    if let Some(sha) = commit_sha {
        if let Ok(output) = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["ls-tree", "-r", "--name-only", "-z", sha])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
        {
            if output.status.success() {
                return String::from_utf8_lossy(&output.stdout)
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
        }
    }
    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
    {
        if output.status.success() {
            return String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    BTreeSet::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn detects_agents_doc_bloat_by_lines_and_bytes() {
        let tmp = TempDir::new().unwrap();
        let long_doc = (0..305)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(tmp.path().join("AGENTS.md"), long_doc).unwrap();
        fs::write(tmp.path().join("CLAUDE.md"), "a".repeat(12 * 1024 + 10)).unwrap();

        let mut cfg = DoctorConfig::new(tmp.path());
        cfg.acceptance_cmds = vec!["cargo test".to_string()];
        cfg.sandbox_probe = Some(SandboxProbeStatus {
            supported: true,
            detail: "ok".to_string(),
        });

        let findings = inspect_project_health(&cfg);
        let bloat: Vec<_> = findings
            .iter()
            .filter(|f| f.code == ProjectHealthCode::AgentsDocBloat)
            .collect();
        assert_eq!(bloat.len(), 2);
        assert_eq!(bloat[0].path.as_deref(), Some("<REPO_ROOT>/AGENTS.md"));
        assert_eq!(bloat[1].path.as_deref(), Some("<REPO_ROOT>/CLAUDE.md"));
    }

    #[test]
    fn detects_broken_links_and_ignores_templates_and_external_urls() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("docs")).unwrap();
        fs::write(tmp.path().join("docs/real.md"), "# Real\n").unwrap();
        fs::write(
            tmp.path().join("AGENTS.md"),
            r#"
See [real](docs/real.md) and [missing](docs/missing.md).
Also check `docs/also-missing.md` and `docs/real.md#section`.
Ignore [external](https://example.com/x), [mail](mailto:a@b.com), [anchor](#top).
Ignore template `.scratch/<brief_id>/spec.md`, `docs/adr/NNNN-*.md`, `crates/*/Cargo.toml`.
Ignore flags `--frozen` and commands `cargo test --workspace`.
"#,
        )
        .unwrap();

        let mut cfg = DoctorConfig::new(tmp.path());
        cfg.acceptance_cmds = vec!["cargo test".to_string()];
        cfg.sandbox_probe = Some(SandboxProbeStatus {
            supported: true,
            detail: "ok".to_string(),
        });

        let findings = inspect_project_health(&cfg);
        let broken: Vec<_> = findings
            .iter()
            .filter(|f| f.code == ProjectHealthCode::AgentsDocBrokenLink)
            .collect();
        assert_eq!(broken.len(), 2, "unexpected broken findings: {broken:?}");
        assert_eq!(
            broken[0].path.as_deref(),
            Some("<REPO_ROOT>/docs/missing.md")
        );
        assert_eq!(
            broken[1].path.as_deref(),
            Some("<REPO_ROOT>/docs/also-missing.md")
        );
    }

    #[test]
    fn detects_missing_acceptance_cmds_sandbox_degraded_pi_missing_and_wsl_mnt() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = DoctorConfig::new(tmp.path());
        cfg.sandbox_mode = SandboxMode::Auto;
        cfg.sandbox_probe = Some(SandboxProbeStatus {
            supported: false,
            detail: "disabled in test".to_string(),
        });
        cfg.pi_binary_path = Some(tmp.path().join("nonexistent-pi"));
        cfg.worktrees_dir = Some(PathBuf::from("/mnt/c/Users/dev/worktrees"));

        let findings = inspect_project_health(&cfg);
        let codes: Vec<_> = findings.iter().map(|f| f.code).collect();
        assert!(codes.contains(&ProjectHealthCode::MissingAcceptanceCmds));
        assert!(codes.contains(&ProjectHealthCode::SandboxDegraded));
        assert!(codes.contains(&ProjectHealthCode::PiBinaryUnavailable));
        assert!(codes.contains(&ProjectHealthCode::Wsl9pSlowMount));
    }
}
