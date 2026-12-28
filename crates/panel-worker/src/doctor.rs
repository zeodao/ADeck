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
use crate::sanitizer::{HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER, WORKTREES_DIR_PLACEHOLDER};
use crate::worktree_mgr::{detect_wsl_mnt_path, is_stale_path, WORKTREES_DIR};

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
    /// Optional project identifier for inspecting `<worktrees_dir>/<project_id>/`.
    pub project_id: Option<String>,
    /// Optional `$HOME` override (used in tests so the real `$HOME` is never inspected).
    pub home_dir: Option<PathBuf>,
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
            project_id: None,
            home_dir: None,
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

    // 5: Deterministic Worktree Hygiene inspection (`ADR-0024`).
    check_worktree_hygiene(cfg, &mut findings);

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

fn check_worktree_hygiene(cfg: &DoctorConfig, findings: &mut Vec<ProjectHealthFinding>) {
    let mut prunable = Vec::new();
    let mut registered_paths = BTreeSet::new();
    let mut active_branches = BTreeSet::new();

    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["worktree", "list", "--porcelain"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let mut cur_path: Option<PathBuf> = None;
            let mut cur_branch: Option<String> = None;
            let mut cur_prunable = false;

            let mut flush = |path: &mut Option<PathBuf>,
                             branch: &mut Option<String>,
                             is_prunable: &mut bool| {
                if let Some(p) = path.take() {
                    let norm = p.canonicalize().unwrap_or_else(|_| p.clone());
                    if *is_prunable {
                        prunable.push(sanitize_hygiene_path(&p, cfg));
                    } else {
                        registered_paths.insert(norm);
                        registered_paths.insert(p);
                        if let Some(b) = branch.take() {
                            active_branches.insert(b);
                        }
                    }
                }
                *branch = None;
                *is_prunable = false;
            };

            for line in stdout.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    flush(&mut cur_path, &mut cur_branch, &mut cur_prunable);
                } else if let Some(rest) = trimmed.strip_prefix("worktree ") {
                    flush(&mut cur_path, &mut cur_branch, &mut cur_prunable);
                    cur_path = Some(PathBuf::from(rest));
                } else if let Some(rest) = trimmed.strip_prefix("branch ") {
                    cur_branch = Some(rest.to_string());
                } else if trimmed.starts_with("prunable") {
                    cur_prunable = true;
                }
            }
            flush(&mut cur_path, &mut cur_branch, &mut cur_prunable);
        }
    }

    // 2. `.stale-*` or unregistered orphan directories under `<worktrees_dir>/<project_id>/`.
    let mut stale_or_orphan_dirs = Vec::new();
    let is_registered = |path: &Path| -> bool {
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        registered_paths.contains(path) || registered_paths.contains(&canon)
    };
    let format_stale_or_orphan = |path: &Path| -> String {
        let display = sanitize_hygiene_path(path, cfg);
        #[cfg(unix)]
        if let Some((current_uid, entry_uid, entry_path)) =
            crate::worktree_mgr::first_owner_uid_mismatch(path)
        {
            return format!(
                "{display} (owner uid mismatch: current uid={current_uid}, found uid={entry_uid} at {})",
                sanitize_hygiene_path(&entry_path, cfg)
            );
        }
        display
    };
    if let (Some(worktrees_dir), Some(project_id)) = (&cfg.worktrees_dir, &cfg.project_id) {
        let project_wt_dir = worktrees_dir.join(project_id);
        if project_wt_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&project_wt_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let stale = is_stale_path(&path);
                    // Native nested `worktrees/` container root: never report the root itself as an
                    // orphan directory; inspect its children instead.
                    if name == WORKTREES_DIR && !stale {
                        inspect_nested_worktrees_dir(
                            &path,
                            cfg,
                            &is_registered,
                            &format_stale_or_orphan,
                            &mut stale_or_orphan_dirs,
                        );
                        continue;
                    }
                    // Ignore legacy `<brief_id>-subagents` container directory itself when empty or holding managed checkouts.
                    let is_subagent_container = name.ends_with("-subagents");
                    if stale || (!is_registered(&path) && !is_subagent_container) {
                        stale_or_orphan_dirs.push(format_stale_or_orphan(&path));
                    }
                }
            }
        }
    }
    stale_or_orphan_dirs.sort();

    // 3. Unmanaged `$HOME/worktrees/<repo_name>/pi-worktree-*` directories.
    let mut unmanaged_pi_worktrees = Vec::new();
    let home_dir = cfg
        .home_dir
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    if let Some(home) = home_dir {
        if let Some(repo_name) = cfg.repo_root.file_name().and_then(|n| n.to_str()) {
            let repo_home_wt = home.join("worktrees").join(repo_name);
            if repo_home_wt.is_dir() {
                if let Ok(entries) = fs::read_dir(&repo_home_wt) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with("pi-worktree-") && entry.path().is_dir() {
                            unmanaged_pi_worktrees.push(sanitize_hygiene_path(&entry.path(), cfg));
                        }
                    }
                }
            }
        }
    }
    unmanaged_pi_worktrees.sort();

    // 4. Dangling `refs/heads/panel/*` and `refs/heads/pi-subagents/*` branches not checked out.
    let mut dangling_branches = Vec::new();
    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args([
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/panel/",
            "refs/heads/pi-subagents/",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
    {
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let refname = line.trim();
                if refname.is_empty() || active_branches.contains(refname) {
                    continue;
                }
                let short = refname.strip_prefix("refs/heads/").unwrap_or(refname);
                dangling_branches.push(short.to_string());
            }
        }
    }
    dangling_branches.sort();

    let total = prunable.len()
        + stale_or_orphan_dirs.len()
        + unmanaged_pi_worktrees.len()
        + dangling_branches.len();
    if total == 0 {
        return;
    }

    let mut detail_lines = Vec::new();
    if !prunable.is_empty() {
        detail_lines.push(format!("prunable registrations: {}", prunable.join(", ")));
    }
    if !stale_or_orphan_dirs.is_empty() {
        detail_lines.push(format!(
            "stale/orphan dirs: {}",
            stale_or_orphan_dirs.join(", ")
        ));
    }
    if !unmanaged_pi_worktrees.is_empty() {
        detail_lines.push(format!(
            "unmanaged pi-worktree dirs: {}",
            unmanaged_pi_worktrees.join(", ")
        ));
    }
    if !dangling_branches.is_empty() {
        detail_lines.push(format!(
            "dangling branches: {}",
            dangling_branches.join(", ")
        ));
    }

    findings.push(ProjectHealthFinding {
        code: ProjectHealthCode::WorktreeHygiene,
        severity: HealthSeverity::Warning,
        summary: format!(
            "Worktree hygiene: {total} residual item(s) ({} prunable, {} stale/orphan, {} unmanaged, {} dangling branch(es))",
            prunable.len(),
            stale_or_orphan_dirs.len(),
            unmanaged_pi_worktrees.len(),
            dangling_branches.len(),
        ),
        detail: Some(detail_lines.join(" | ")),
        path: None,
    });
}

fn inspect_nested_worktrees_dir(
    root: &Path,
    cfg: &DoctorConfig,
    is_registered: &impl Fn(&Path) -> bool,
    format_stale_or_orphan: &impl Fn(&Path) -> String,
    out: &mut Vec<String>,
) {
    let Ok(nested_entries) = fs::read_dir(root) else {
        return;
    };
    let mut has_nested_entry = false;
    for nested in nested_entries.flatten() {
        let nested_path = nested.path();
        if !nested_path.is_dir() {
            continue;
        }
        has_nested_entry = true;
        let nested_name = nested.file_name().to_string_lossy().into_owned();
        if is_stale_path(&nested_path) {
            out.push(format_stale_or_orphan(&nested_path));
            continue;
        }
        if !nested_name.ends_with("-integration") {
            if !is_registered(&nested_path) {
                out.push(format_stale_or_orphan(&nested_path));
            }
            continue;
        }
        let Ok(grandchildren) = fs::read_dir(&nested_path) else {
            continue;
        };
        let gc_paths: Vec<PathBuf> = grandchildren.flatten().map(|gc| gc.path()).collect();
        if gc_paths.is_empty() {
            out.push(sanitize_hygiene_path(&nested_path, cfg));
            continue;
        }
        for gc_path in gc_paths {
            if is_stale_path(&gc_path) || !is_registered(&gc_path) {
                out.push(format_stale_or_orphan(&gc_path));
            }
        }
    }
    if !has_nested_entry {
        out.push(sanitize_hygiene_path(root, cfg));
    }
}

fn sanitize_hygiene_path(path: &Path, cfg: &DoctorConfig) -> String {
    if let Some(worktrees_dir) = &cfg.worktrees_dir {
        if let Ok(rel) = path.strip_prefix(worktrees_dir) {
            return format!("{WORKTREES_DIR_PLACEHOLDER}/{}", rel.display());
        }
        if let Ok(wt_canon) = worktrees_dir.canonicalize() {
            let p_canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if let Ok(rel) = p_canon.strip_prefix(&wt_canon) {
                return format!("{WORKTREES_DIR_PLACEHOLDER}/{}", rel.display());
            }
        }
    }
    if let Ok(rel) = path.strip_prefix(&cfg.repo_root) {
        return format!("{REPO_ROOT_PLACEHOLDER}/{}", rel.display());
    }
    let home = cfg
        .home_dir
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    if let Some(home_dir) = home {
        if let Ok(rel) = path.strip_prefix(&home_dir) {
            return format!("{HOME_PLACEHOLDER}/{}", rel.display());
        }
    }
    path.display().to_string()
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

    #[test]
    fn detects_worktree_hygiene_issues_across_all_four_categories() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("my-repo");
        let worktrees = tmp.path().join("worktrees");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(worktrees.join("proj-1")).unwrap();
        fs::create_dir_all(home.join("worktrees/my-repo/pi-worktree-manual")).unwrap();

        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "# hi\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);

        // 1. Prunable worktree registration.
        let prunable_path = worktrees.join("proj-1/brief-gone-integration");
        run(&[
            "worktree",
            "add",
            "-b",
            "panel/brief-gone/integration",
            prunable_path.to_str().unwrap(),
            "HEAD",
        ]);
        fs::remove_dir_all(&prunable_path).unwrap();

        // 2. `.stale-*` orphan directory.
        fs::create_dir_all(worktrees.join("proj-1/brief-old-integration.stale-123")).unwrap();

        // 4. Dangling `pi-subagents/*` branch.
        run(&["branch", "pi-subagents/dangling-1", "HEAD"]);

        let mut cfg = DoctorConfig::new(&repo);
        cfg.worktrees_dir = Some(worktrees);
        cfg.project_id = Some("proj-1".to_string());
        cfg.home_dir = Some(home);
        cfg.acceptance_cmds = vec!["cargo test".to_string()];
        cfg.sandbox_probe = Some(SandboxProbeStatus {
            supported: true,
            detail: "ok".to_string(),
        });

        let findings = inspect_project_health(&cfg);
        let hygiene: Vec<_> = findings
            .iter()
            .filter(|f| f.code == ProjectHealthCode::WorktreeHygiene)
            .collect();
        assert_eq!(hygiene.len(), 1, "expected 1 hygiene finding: {findings:?}");
        assert_eq!(hygiene[0].severity, HealthSeverity::Warning);
        let detail = hygiene[0].detail.as_deref().unwrap_or_default();
        assert!(detail.contains("prunable registrations:"), "{detail}");
        assert!(detail.contains("stale/orphan dirs:"), "{detail}");
        assert!(detail.contains("unmanaged pi-worktree dirs:"), "{detail}");
        assert!(detail.contains("dangling branches:"), "{detail}");
        assert!(detail.contains("pi-subagents/dangling-1"), "{detail}");
        assert!(detail.contains("<WORKTREES_DIR>"), "{detail}");
        assert!(detail.contains("<HOME>"), "{detail}");
    }

    #[test]
    fn worktree_hygiene_handles_nested_worktrees_container_without_false_positives() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("nested-repo");
        let worktrees = tmp.path().join("worktrees");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(worktrees.join("proj-1/worktrees/brief-active-integration")).unwrap();
        fs::create_dir_all(&home).unwrap();

        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "# hi\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);

        // Registered active subagent checkout inside native nested `worktrees/<brief_id>-integration/`.
        let active_pi = worktrees.join("proj-1/worktrees/brief-active-integration/pi-worktree-1");
        run(&[
            "worktree",
            "add",
            "-b",
            "pi-subagents/active-1",
            active_pi.to_str().unwrap(),
            "HEAD",
        ]);

        let mut cfg = DoctorConfig::new(&repo);
        cfg.worktrees_dir = Some(worktrees.clone());
        cfg.project_id = Some("proj-1".to_string());
        cfg.home_dir = Some(home);
        cfg.acceptance_cmds = vec!["cargo test".to_string()];
        cfg.sandbox_probe = Some(SandboxProbeStatus {
            supported: true,
            detail: "ok".to_string(),
        });

        // Clean active nested worktree must produce ZERO hygiene findings.
        let findings = inspect_project_health(&cfg);
        assert!(
            !findings
                .iter()
                .any(|f| f.code == ProjectHealthCode::WorktreeHygiene),
            "expected no hygiene finding for active nested worktree: {findings:?}"
        );

        // Add an empty leftover nested container and a dangling branch; both must be reported.
        fs::create_dir_all(worktrees.join("proj-1/worktrees/brief-empty-integration")).unwrap();
        run(&["branch", "pi-subagents/dangling-nested", "HEAD"]);
        let findings = inspect_project_health(&cfg);
        let hygiene = findings
            .iter()
            .find(|f| f.code == ProjectHealthCode::WorktreeHygiene)
            .expect("expected hygiene finding");
        let detail = hygiene.detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains("proj-1/worktrees/brief-empty-integration"),
            "expected empty nested container in detail: {detail}"
        );
        assert!(
            !detail.ends_with("proj-1/worktrees"),
            "top-level worktrees/ container itself must not be flagged as orphan: {detail}"
        );
        assert!(
            detail.contains("pi-subagents/dangling-nested"),
            "expected dangling branch in detail: {detail}"
        );
    }
}
