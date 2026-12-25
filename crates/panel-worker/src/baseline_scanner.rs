//! Project baseline scan: builds a sanitized `RepoBaselineFacts` for a bound repository.
//!
//! `panel-hub` binds a project and, whenever `HEAD` advances, asks the Worker for fresh baseline
//! facts so Stage 1 and Stage 2 always start from accurate repository context (GLOSSARY §3). The
//! scan reads only manifests and `git` metadata — never source file contents — so proprietary
//! implementation never leaves the workstation through this path. Whatever it extracts still goes
//! through [`Sanitizer::scrub_and_validate`] before it can be considered reportable.
//!
//! The file list comes from `git ls-files --cached --others --exclude-standard`, so `.gitignore`
//! is honoured by Git itself instead of a hand-rolled matcher.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use panel_protocol::{ModuleTopologyEntry, RepoBaselineFacts};
use regex::Regex;

use crate::doctor::{inspect_project_health, DoctorConfig};
use crate::sandbox::{SandboxMode, SandboxProbeStatus};
use crate::sanitizer::{
    Sanitizer, SanitizerConfig, SanitizerError, DEFAULT_MAX_IMPL_LINES, REPO_ROOT_PLACEHOLDER,
};

/// Directory names never treated as modules, even if Git tracks a manifest inside them.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".pi",
    ".scratch",
    ".venv",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
    "vendor",
];

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a baseline scan could not produce reportable `RepoBaselineFacts`.
#[derive(Debug, thiserror::Error)]
pub enum BaselineScanError {
    /// The repository root could not be resolved on disk.
    #[error("repository root `{path}` is not usable: {source}")]
    RepoRootUnavailable {
        /// The path as supplied by the caller.
        path: String,
        /// Underlying filesystem error.
        #[source]
        source: std::io::Error,
    },
    /// The directory exists but carries no committed `HEAD`, so there is nothing to bind to.
    #[error("`{path}` is not a Git repository with a committed HEAD")]
    NotAGitRepository {
        /// Canonical repository root.
        path: String,
    },
    /// A `git` invocation failed.
    #[error("`{command}` failed: {stderr}")]
    GitCommandFailed {
        /// The command that failed, rendered for a log line.
        command: String,
        /// Trimmed stderr.
        stderr: String,
    },
    /// `git` could not be spawned at all.
    #[error("could not run Git: {0}")]
    GitUnavailable(#[source] std::io::Error),
    /// A manifest matched by the scan could not be read.
    #[error("manifest `{path}` could not be read: {source}")]
    ManifestUnreadable {
        /// `<REPO_ROOT>`-relative manifest path.
        path: String,
        /// Underlying filesystem error.
        #[source]
        source: std::io::Error,
    },
    /// The scan produced facts that would leak something, so they are not reportable.
    #[error(transparent)]
    Sanitizer(#[from] SanitizerError),
}

// ---------------------------------------------------------------------------
// Scanner
// ---------------------------------------------------------------------------

/// Optional workstation & project context injected into [`BaselineScanner::scan_branch_with_health`].
#[derive(Debug, Clone, Default)]
pub struct BaselineHealthContext {
    /// Configured `global_acceptance_cmds` for this project.
    pub acceptance_cmds: Vec<String>,
    /// Configured Landlock sandbox mode.
    pub sandbox_mode: SandboxMode,
    /// Optional pre-computed Landlock probe.
    pub sandbox_probe: Option<SandboxProbeStatus>,
    /// Optional `pi` binary path.
    pub pi_binary_path: Option<PathBuf>,
    /// Optional Worker `worktrees_dir`.
    pub worktrees_dir: Option<PathBuf>,
}

/// Extracts sanitized `RepoBaselineFacts` from a real Git repository.
#[derive(Debug, Clone)]
pub struct BaselineScanner {
    project_id: String,
    home_dir: Option<PathBuf>,
    max_impl_lines: usize,
}

impl BaselineScanner {
    /// Binds the scanner to one project id; the home directory falls back to `$HOME`.
    pub fn new(project_id: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            home_dir: None,
            max_impl_lines: DEFAULT_MAX_IMPL_LINES,
        }
    }

    /// Overrides the home directory used for `<HOME>` normalization (tests stay hermetic).
    pub fn with_home_dir(mut self, home_dir: impl Into<PathBuf>) -> Self {
        self.home_dir = Some(home_dir.into());
        self
    }

    /// Overrides the L3 implementation-block threshold handed to the [`Sanitizer`].
    pub fn with_max_impl_lines(mut self, max_impl_lines: usize) -> Self {
        self.max_impl_lines = max_impl_lines;
        self
    }

    /// Scans `repo_root` at `HEAD`, returning facts that already passed the [`Sanitizer`].
    pub fn scan(&self, repo_root: &Path) -> Result<RepoBaselineFacts, BaselineScanError> {
        self.scan_branch(repo_root, None)
    }

    /// Scans `repo_root` anchored to `refs/heads/<target_branch>` (falling back to `HEAD` when
    /// `target_branch` is `None` or the branch ref does not yet exist), so throwaway checkouts in
    /// `repo_root` do not pollute project baselines (`ADR-0017`).
    pub fn scan_branch(
        &self,
        repo_root: &Path,
        target_branch: Option<&str>,
    ) -> Result<RepoBaselineFacts, BaselineScanError> {
        self.scan_branch_with_health(repo_root, target_branch, &BaselineHealthContext::default())
    }

    /// Scans `repo_root` anchored to `refs/heads/<target_branch>` and runs deterministic project
    /// health checks using `health_ctx`, populating `RepoBaselineFacts.health_findings`.
    pub fn scan_branch_with_health(
        &self,
        repo_root: &Path,
        target_branch: Option<&str>,
        health_ctx: &BaselineHealthContext,
    ) -> Result<RepoBaselineFacts, BaselineScanError> {
        let root =
            repo_root
                .canonicalize()
                .map_err(|source| BaselineScanError::RepoRootUnavailable {
                    path: repo_root.display().to_string(),
                    source,
                })?;

        let head_commit_sha = self.branch_commit_sha(&root, target_branch)?;
        let files = self.tracked_files(&root)?;
        let modules = discover_modules(&root, &files)?;

        let doctor_cfg = DoctorConfig {
            repo_root: root.clone(),
            worktrees_dir: health_ctx.worktrees_dir.clone(),
            acceptance_cmds: health_ctx.acceptance_cmds.clone(),
            sandbox_mode: health_ctx.sandbox_mode,
            sandbox_probe: health_ctx.sandbox_probe.clone(),
            pi_binary_path: health_ctx.pi_binary_path.clone(),
            commit_sha: Some(head_commit_sha.clone()),
            project_id: Some(self.project_id.clone()),
            home_dir: None,
        };
        let health_findings = inspect_project_health(&doctor_cfg);

        let mut facts = RepoBaselineFacts {
            project_id: self.project_id.clone(),
            head_commit_sha,
            tech_stack: detect_tech_stack(&root, &files, &modules),
            module_topology: module_entries(&modules),
            build_and_test_cmds: detect_commands(&root, &files, &modules),
            health_findings,
            scanned_at_ms: unix_millis(),
        };

        self.sanitizer_for(&root).scrub_and_validate(&mut facts)?;
        Ok(facts)
    }

    fn branch_commit_sha(
        &self,
        root: &Path,
        target_branch: Option<&str>,
    ) -> Result<String, BaselineScanError> {
        if let Some(branch) = target_branch.map(str::trim).filter(|b| !b.is_empty()) {
            let ref_name = format!("refs/heads/{branch}");
            if let Ok(sha) = git_output(root, &["rev-parse", "--verify", "--quiet", &ref_name]) {
                let trimmed = sha.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
                }
            }
        }
        match git_output(root, &["rev-parse", "HEAD"]) {
            Ok(output) => Ok(output.trim().to_string()),
            Err(BaselineScanError::GitCommandFailed { .. }) => {
                Err(BaselineScanError::NotAGitRepository {
                    path: root.display().to_string(),
                })
            }
            Err(other) => Err(other),
        }
    }

    /// Every tracked or untracked-but-not-ignored file, so `.gitignore` is honoured by Git itself.
    fn tracked_files(&self, root: &Path) -> Result<Vec<PathBuf>, BaselineScanError> {
        let raw = git_output(
            root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        )?;
        let mut files: Vec<PathBuf> = raw
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(PathBuf::from)
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    fn sanitizer_for(&self, root: &Path) -> Sanitizer {
        let home_dir = self
            .home_dir
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| root.to_path_buf());
        Sanitizer::new(
            SanitizerConfig::new(root, home_dir)
                .with_max_impl_lines(self.max_impl_lines)
                .with_enabled(true),
        )
    }
}

// ---------------------------------------------------------------------------
// Scanner internals (implemented below)
// ---------------------------------------------------------------------------

fn git_output(root: &Path, args: &[&str]) -> Result<String, BaselineScanError> {
    let rendered = format!("git -C {} {}", root.display(), args.join(" "));
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(BaselineScanError::GitUnavailable)?;
    if !output.status.success() {
        return Err(BaselineScanError::GitCommandFailed {
            command: rendered,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Manifest discovery
// ---------------------------------------------------------------------------

/// A manifest that declares a module. Declaration order is the priority order used when a
/// directory carries more than one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ManifestKind {
    Cargo,
    PackageJson,
    PyProject,
    GoMod,
}

impl ManifestKind {
    fn from_file_name(name: &str) -> Option<Self> {
        match name {
            "Cargo.toml" => Some(Self::Cargo),
            "package.json" => Some(Self::PackageJson),
            "pyproject.toml" => Some(Self::PyProject),
            "go.mod" => Some(Self::GoMod),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Cargo => "Rust crate",
            Self::PackageJson => "Node package",
            Self::PyProject => "Python package",
            Self::GoMod => "Go module",
        }
    }
}

/// One module discovered from its manifests.
struct ModuleRecord {
    relative_dir: PathBuf,
    manifests: BTreeMap<ManifestKind, PathBuf>,
    summary: String,
    /// Lexically normalized sibling module directories declared as local path dependencies.
    dependencies: Vec<PathBuf>,
}

fn path_is_skipped(relative: &Path) -> bool {
    relative.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| SKIPPED_DIRS.contains(&name))
    })
}

fn read_manifest(root: &Path, relative: &Path) -> Result<String, BaselineScanError> {
    fs::read_to_string(root.join(relative)).map_err(|source| {
        BaselineScanError::ManifestUnreadable {
            path: relative.display().to_string(),
            source,
        }
    })
}

fn discover_modules(
    root: &Path,
    files: &[PathBuf],
) -> Result<Vec<ModuleRecord>, BaselineScanError> {
    let mut by_dir: BTreeMap<PathBuf, BTreeMap<ManifestKind, PathBuf>> = BTreeMap::new();
    for file in files {
        if path_is_skipped(file) {
            continue;
        }
        let Some(file_name) = file.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(kind) = ManifestKind::from_file_name(file_name) else {
            continue;
        };
        let dir = file.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        by_dir.entry(dir).or_default().insert(kind, file.clone());
    }

    let mut modules = Vec::new();
    for (relative_dir, manifests) in by_dir {
        if relative_dir.as_os_str().is_empty() && is_workspace_only_root(root, &manifests, files) {
            // The repository root only aggregates members; the members are the modules.
            continue;
        }
        let mut record = ModuleRecord {
            summary: String::new(),
            dependencies: Vec::new(),
            relative_dir,
            manifests,
        };
        record.summary = module_summary(root, &record)?;
        record.dependencies = module_path_dependencies(root, &record)?;
        modules.push(record);
    }
    Ok(modules)
}

/// True when the repository root only aggregates members, so it is not itself a module.
///
/// Only a **root** `pnpm-workspace.yaml` counts. A nested one (`apps/web/pnpm-workspace.yaml`)
/// declares that subdirectory as an aggregator of its own packages and says nothing about the root
/// manifest, so it must not hide a root `[package]`.
fn is_workspace_only_root(
    root: &Path,
    manifests: &BTreeMap<ManifestKind, PathBuf>,
    files: &[PathBuf],
) -> bool {
    if files.iter().any(|file| {
        file.components().count() == 1
            && file
                .file_name()
                .is_some_and(|name| name == "pnpm-workspace.yaml")
    }) {
        return true;
    }
    let Some(cargo_manifest) = manifests.get(&ManifestKind::Cargo) else {
        return false;
    };
    read_manifest(root, cargo_manifest).is_ok_and(|text| {
        text.contains("[workspace]") && !text.lines().any(|line| line.trim() == "[package]")
    })
}

fn module_summary(root: &Path, record: &ModuleRecord) -> Result<String, BaselineScanError> {
    let Some((kind, manifest)) = record.manifests.iter().next() else {
        return Ok("module".to_string());
    };
    let text = read_manifest(root, manifest)?;
    let description = match kind {
        ManifestKind::Cargo => toml_string_value(&text, &["package"], "description"),
        ManifestKind::PyProject => {
            toml_string_value(&text, &["project", "tool.poetry"], "description")
        }
        ManifestKind::PackageJson => serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|json| json["description"].as_str().map(str::to_string)),
        ManifestKind::GoMod => go_module_name(&text).map(|name| format!("Go module `{name}`")),
    };
    Ok(description.unwrap_or_else(|| format!("{} module", kind.label())))
}

fn module_path_dependencies(
    root: &Path,
    record: &ModuleRecord,
) -> Result<Vec<PathBuf>, BaselineScanError> {
    let Some(cargo_manifest) = record.manifests.get(&ManifestKind::Cargo) else {
        return Ok(Vec::new());
    };
    let text = read_manifest(root, cargo_manifest)?;
    let mut dependencies: Vec<PathBuf> = cargo_path_dependencies(&text)
        .iter()
        .map(|path| normalize_relative(&record.relative_dir.join(path)))
        .collect();
    dependencies.sort();
    dependencies.dedup();
    Ok(dependencies)
}

fn module_entries(modules: &[ModuleRecord]) -> Vec<ModuleTopologyEntry> {
    let known: BTreeSet<&PathBuf> = modules.iter().map(|module| &module.relative_dir).collect();
    modules
        .iter()
        .map(|module| {
            let mut depends_on: Vec<String> = module
                .dependencies
                .iter()
                .filter(|dependency| known.contains(dependency))
                .map(|dependency| module_path(dependency))
                .collect();
            depends_on.sort();
            depends_on.dedup();
            ModuleTopologyEntry {
                path: module_path(&module.relative_dir),
                summary: module.summary.clone(),
                depends_on,
            }
        })
        .collect()
}

fn module_path(relative_dir: &Path) -> String {
    let components: Vec<&str> = relative_dir
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    if components.is_empty() {
        REPO_ROOT_PLACEHOLDER.to_string()
    } else {
        format!("{REPO_ROOT_PLACEHOLDER}/{}", components.join("/"))
    }
}

fn normalize_relative(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

// ---------------------------------------------------------------------------
// Manifest parsing
// ---------------------------------------------------------------------------

/// Inline cargo dependency with a local path: `core = { path = "../core" }`.
static CARGO_INLINE_PATH_DEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*[A-Za-z0-9_-]+\s*=\s*\{[^}]*\bpath\s*=\s*"([^"]+)""#)
        .expect("valid cargo inline path dependency regex")
});

fn cargo_path_dependencies(text: &str) -> Vec<String> {
    let mut dependencies: Vec<String> = Vec::new();
    let mut in_dependency_table = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(captures) = CARGO_INLINE_PATH_DEP.captures(trimmed) {
            if let Some(path) = captures.get(1) {
                dependencies.push(path.as_str().to_string());
            }
            continue;
        }
        if trimmed.starts_with('[') {
            in_dependency_table = trimmed.starts_with("[dependencies.")
                || trimmed.starts_with("[dev-dependencies.")
                || trimmed.starts_with("[build-dependencies.");
            continue;
        }
        if !in_dependency_table {
            continue;
        }
        if let Some(value) = trimmed
            .strip_prefix("path")
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('='))
            .map(|value| value.trim().trim_matches('"'))
        {
            if !value.is_empty() {
                dependencies.push(value.to_string());
            }
        }
    }
    dependencies.sort();
    dependencies.dedup();
    dependencies
}

/// Reads `key = "value"` inside one of `sections` (a deliberately small TOML subset).
///
/// A manifest description is free text, so both TOML string forms are read whole: a basic string
/// (`"…"`, with `\"`, `\\`, `\n`, `\t`, `\uXXXX` escapes) and a literal string (`'…'`, where a
/// backslash is just a backslash). Splitting on the first `"` would report a fragment of
/// `description = "the \"panel\" shell"`.
fn toml_string_value(text: &str, sections: &[&str], key: &str) -> Option<String> {
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[') {
            if !rest.starts_with('[') {
                section = rest.trim_end_matches(']').trim().to_string();
                continue;
            }
        }
        if !sections.contains(&section.as_str()) {
            continue;
        }
        let value = trimmed
            .strip_prefix(key)
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('='))
            .map(str::trim);
        if let Some(value) = value {
            if let Some(parsed) = toml_string_literal(value) {
                if !parsed.is_empty() {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

/// One TOML string value (basic or literal form) at the start of `value`.
///
/// Basic strings decode the escape set that appears in a real manifest — `\"`, `\\`, `\n`, `\t`, `\r`,
/// `\uXXXX` — and the literal form (`'…'`) keeps every character as written.
fn toml_string_literal(value: &str) -> Option<String> {
    let chars: Vec<char> = value.chars().collect();
    match chars.first()? {
        '"' => {
            let mut out = String::new();
            let mut index = 1usize;
            while index < chars.len() {
                match chars[index] {
                    '"' => return Some(out),
                    '\\' => {
                        let escaped = *chars.get(index + 1)?;
                        index += 2;
                        match escaped {
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'r' => out.push('\r'),
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            // `\uXXXX` is one scalar: four hex digits, per the TOML basic string.
                            'u' => {
                                let digits: String = chars.get(index..index + 4)?.iter().collect();
                                let scalar = u32::from_str_radix(&digits, 16)
                                    .ok()
                                    .and_then(char::from_u32);
                                match scalar {
                                    Some(character) => {
                                        out.push(character);
                                        index += 4;
                                    }
                                    // Not an escape this parser understands: keep it verbatim rather
                                    // than dropping the text.
                                    None => {
                                        out.push('u');
                                    }
                                }
                            }
                            other => out.push(other),
                        }
                    }
                    other => {
                        out.push(other);
                        index += 1;
                    }
                }
            }
            None
        }
        '\'' => {
            let rest: String = chars[1..].iter().collect();
            let end = rest.find('\'')?;
            Some(rest[..end].to_string())
        }
        _ => None,
    }
}

fn go_module_name(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("module ")
            .map(|name| name.trim().to_string())
    })
}

fn package_json(root: &Path, relative: &Path) -> Option<serde_json::Value> {
    let text = read_manifest(root, relative).ok()?;
    serde_json::from_str(&text).ok()
}

// ---------------------------------------------------------------------------
// Tech stack and commands
// ---------------------------------------------------------------------------

/// Framework/dependency names promoted into `tech_stack` when present in any `package.json`.
const KNOWN_NODE_DEPS: &[&str] = &[
    "@angular/core",
    "express",
    "fastify",
    "jest",
    "koa",
    "next",
    "nuxt",
    "react",
    "solid-js",
    "svelte",
    "tailwindcss",
    "typescript",
    "vite",
    "vitest",
    "vue",
];

fn has_file_named(files: &[PathBuf], name: &str) -> bool {
    files
        .iter()
        .any(|file| file.file_name().is_some_and(|candidate| candidate == name))
}

fn detect_tech_stack(root: &Path, files: &[PathBuf], modules: &[ModuleRecord]) -> Vec<String> {
    let mut stack: BTreeSet<String> = BTreeSet::new();

    let has_cargo = modules
        .iter()
        .any(|module| module.manifests.contains_key(&ManifestKind::Cargo));
    if has_cargo {
        stack.insert("rust".to_string());
    }
    if root_manifest_text(root, files, ManifestKind::Cargo)
        .is_some_and(|text| text.contains("[workspace]"))
    {
        stack.insert("cargo-workspace".to_string());
    }
    if has_file_named(files, "pnpm-workspace.yaml") {
        stack.insert("pnpm-workspace".to_string());
    }
    if has_file_named(files, "package.json") {
        stack.insert("node".to_string());
    }
    if has_file_named(files, "tsconfig.json") {
        stack.insert("typescript".to_string());
    }
    if has_file_named(files, "pyproject.toml") || has_file_named(files, "requirements.txt") {
        stack.insert("python".to_string());
    }
    if has_file_named(files, "go.mod") {
        stack.insert("go".to_string());
    }
    if has_file_named(files, "Makefile") {
        stack.insert("make".to_string());
    }
    if files.iter().any(|file| {
        let mut components = file.components();
        component_matches(components.next(), ".github")
            && component_matches(components.next(), "workflows")
            && file
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension == "yml" || extension == "yaml")
    }) {
        stack.insert("github-actions".to_string());
    }

    for package in package_manifests(root, modules) {
        for dependency in package_dependency_names(&package) {
            if KNOWN_NODE_DEPS.contains(&dependency.as_str()) {
                stack.insert(dependency);
            }
        }
    }

    stack.into_iter().collect()
}

fn component_matches(component: Option<std::path::Component<'_>>, expected: &str) -> bool {
    component
        .and_then(|component| component.as_os_str().to_str())
        .is_some_and(|name| name == expected)
}

/// Text of a repository-root manifest picked out of the tracked file list.
fn root_manifest_text(root: &Path, files: &[PathBuf], kind: ManifestKind) -> Option<String> {
    files
        .iter()
        .filter(|file| file.components().count() == 1)
        .filter(|file| {
            file.file_name()
                .and_then(|name| name.to_str())
                .and_then(ManifestKind::from_file_name)
                .is_some_and(|candidate| candidate == kind)
        })
        .find_map(|file| read_manifest(root, file).ok())
}

fn package_manifests(root: &Path, modules: &[ModuleRecord]) -> Vec<serde_json::Value> {
    modules
        .iter()
        .filter_map(|module| module.manifests.get(&ManifestKind::PackageJson))
        .filter_map(|relative| package_json(root, relative))
        .collect()
}

fn package_dependency_names(package: &serde_json::Value) -> Vec<String> {
    let mut names = Vec::new();
    for key in ["dependencies", "devDependencies", "peerDependencies"] {
        if let Some(entries) = package[key].as_object() {
            names.extend(entries.keys().cloned());
        }
    }
    names
}

fn package_script_names(package: &serde_json::Value) -> Vec<String> {
    package["scripts"]
        .as_object()
        .map(|scripts| scripts.keys().cloned().collect())
        .unwrap_or_default()
}

fn detect_commands(root: &Path, files: &[PathBuf], modules: &[ModuleRecord]) -> Vec<String> {
    let mut commands: Vec<String> = Vec::new();
    let mut push = |command: String| {
        if !commands.contains(&command) {
            commands.push(command);
        }
    };

    let has_cargo = modules
        .iter()
        .any(|module| module.manifests.contains_key(&ManifestKind::Cargo));
    let cargo_workspace = root_manifest_text(root, files, ManifestKind::Cargo)
        .is_some_and(|text| text.contains("[workspace]"));

    if files.iter().any(|file| {
        file.to_str()
            .is_some_and(|path| path == "scripts/test-all.sh")
    }) {
        push("bash scripts/test-all.sh".to_string());
    }

    if cargo_workspace {
        push("cargo build --workspace".to_string());
        push("cargo test --workspace".to_string());
        push("cargo clippy --workspace --all-targets -- -D warnings".to_string());
    } else if has_cargo {
        push("cargo build".to_string());
        push("cargo test".to_string());
        push("cargo clippy --all-targets -- -D warnings".to_string());
    }

    let packages = package_manifests(root, modules);
    let scripts: BTreeSet<String> = packages.iter().flat_map(package_script_names).collect();
    let pnpm_workspace = has_file_named(files, "pnpm-workspace.yaml");
    if pnpm_workspace {
        for script in ["build", "test", "typecheck"] {
            if scripts.contains(script) {
                push(format!("pnpm -r --if-present run {script}"));
            }
        }
    } else if !packages.is_empty() {
        for script in ["build", "typecheck", "test"] {
            if scripts.contains(script) {
                push(if script == "test" {
                    "npm test".to_string()
                } else {
                    format!("npm run {script}")
                });
            }
        }
    }

    if has_file_named(files, "pyproject.toml") || has_file_named(files, "requirements.txt") {
        push("python -m pytest".to_string());
    }
    if has_file_named(files, "go.mod") {
        push("go build ./...".to_string());
        push("go test ./...".to_string());
    }
    if has_file_named(files, "Makefile") {
        push("make".to_string());
        let has_test_target = files
            .iter()
            .find(|file| file.file_name().is_some_and(|name| name == "Makefile"))
            .and_then(|file| fs::read_to_string(root.join(file)).ok())
            .is_some_and(|text| {
                text.lines()
                    .any(|line| line.trim_start().starts_with("test:"))
            });
        if has_test_target {
            push("make test".to_string());
        }
    }

    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const PROJECT_ID: &str = "project-7";
    const HOME: &str = "/home/alice";

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("temp dir");
            let root = temp.path().canonicalize().expect("canonical temp dir");
            run_git(&root, &["init", "-q"]);
            Self { _temp: temp, root }
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create fixture dir");
            }
            fs::write(path, contents).expect("write fixture file");
        }

        fn commit(&self) -> String {
            run_git(&self.root, &["add", "-A"]);
            run_git(
                &self.root,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "fixture",
                ],
            );
            git_output(&self.root, &["rev-parse", "HEAD"])
                .expect("rev-parse")
                .trim()
                .to_string()
        }

        fn scanner(&self) -> BaselineScanner {
            BaselineScanner::new(PROJECT_ID).with_home_dir(HOME)
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "panel-fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "panel-fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git must be installed to run the baseline scanner tests");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn workspace_fixture() -> Fixture {
        let fixture = Fixture::new();
        fixture.write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        );
        fixture.write(
            "crates/core/Cargo.toml",
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\ndescription = \"shared domain types\"\n",
        );
        fixture.write(
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\ndescription = \"application shell\"\n\n\
             [dependencies]\ncore = { path = \"../core\" }\n",
        );
        fixture.write("crates/core/src/lib.rs", "pub fn core() {}\n");
        fixture.write("crates/app/src/main.rs", "fn main() {}\n");
        fixture.write("apps/web/package.json", "{\n  \"name\": \"web\",\n  \"version\": \"0.1.0\",\n  \"scripts\": {\"build\": \"vite build\", \"test\": \"vitest run\"},\n  \"devDependencies\": {\"typescript\": \"^5.6.0\", \"react\": \"^19.0.0\"}\n}\n");
        fixture.write(
            "scripts/test-all.sh",
            "#!/usr/bin/env bash\nset -euo pipefail\n",
        );
        fixture.write(
            "README.md",
            "# panel\n\nInternal mirror lives at 10.10.2.5 and the registry is registry.corp.internal.\n",
        );
        fixture.write(
            "target/ignored/Cargo.toml",
            "[package]\nname = \"ignored\"\n",
        );
        fixture.write(".gitignore", "target/\n");
        fixture.commit();
        fixture
    }

    #[test]
    fn scan_extracts_head_sha_tech_stack_topology_and_commands() {
        let fixture = workspace_fixture();
        let expected_head = git_output(&fixture.root, &["rev-parse", "HEAD"]).unwrap();
        let expected_head = expected_head.trim();

        let facts = fixture
            .scanner()
            .scan(&fixture.root)
            .expect("a real Git repository scans cleanly");

        assert_eq!(facts.project_id, PROJECT_ID);
        assert_eq!(facts.head_commit_sha, expected_head);

        for expected in ["rust", "cargo-workspace", "node", "typescript", "react"] {
            assert!(
                facts.tech_stack.iter().any(|stack| stack == expected),
                "tech_stack {expected:?} missing from {:?}",
                facts.tech_stack
            );
        }
        assert!(
            !facts.tech_stack.iter().any(|stack| stack == "ignored"),
            "gitignored manifests must not contribute: {:?}",
            facts.tech_stack
        );

        let commands = facts.build_and_test_cmds.join("\n");
        assert!(commands.contains("bash scripts/test-all.sh"), "{commands}");
        assert!(commands.contains("cargo test --workspace"), "{commands}");
        assert!(commands.contains("npm run build"), "{commands}");

        let paths: Vec<&str> = facts
            .module_topology
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        for expected in [
            "<REPO_ROOT>/crates/core",
            "<REPO_ROOT>/crates/app",
            "<REPO_ROOT>/apps/web",
        ] {
            assert!(
                paths.contains(&expected),
                "{expected} missing from {paths:?}"
            );
        }
        assert!(
            !paths.iter().any(|path| path.starts_with('/')),
            "every module path must be <REPO_ROOT>-normalized: {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains("target/ignored")),
            "gitignored modules must not appear: {paths:?}"
        );
        assert!(facts.scanned_at_ms > 0);
    }

    #[test]
    fn scan_normalizes_manifest_descriptions_into_repo_root_placeholders() {
        let fixture = Fixture::new();
        let description = format!("web console rooted at {}/apps/web", fixture.root.display());
        fixture.write(
            "apps/web/package.json",
            &format!(
                "{{\n  \"name\": \"web\",\n  \"description\": {},\n  \"scripts\": {{\"test\": \"vitest run\"}}\n}}\n",
                serde_json::to_string(&description).expect("json string")
            ),
        );
        fixture.commit();

        let facts = fixture.scanner().scan(&fixture.root).expect("clean scan");
        let summary = facts
            .module_topology
            .iter()
            .find(|entry| entry.path == "<REPO_ROOT>/apps/web")
            .map(|entry| entry.summary.clone())
            .expect("apps/web module");
        assert!(summary.contains("<REPO_ROOT>"), "summary was {summary:?}");
        assert!(
            !summary.contains(&fixture.root.display().to_string()),
            "absolute repo path leaked into {summary:?}"
        );
    }

    #[test]
    fn scan_resolves_local_cargo_path_dependencies() {
        let fixture = workspace_fixture();
        let facts = fixture.scanner().scan(&fixture.root).expect("clean scan");
        let app = facts
            .module_topology
            .iter()
            .find(|entry| entry.path == "<REPO_ROOT>/crates/app")
            .expect("crates/app module");
        assert_eq!(
            app.depends_on,
            vec!["<REPO_ROOT>/crates/core".to_string()],
            "path dependencies must resolve to sibling modules"
        );
    }

    #[test]
    fn scan_output_passes_the_sanitizer_with_zero_violations() {
        let fixture = workspace_fixture();
        let mut facts = fixture.scanner().scan(&fixture.root).expect("clean scan");

        let sanitizer = Sanitizer::new(SanitizerConfig::new(&fixture.root, HOME));
        let outcome = sanitizer.scrub_and_validate(&mut facts);
        assert!(
            outcome.is_ok(),
            "scanned facts must be reportable: {:?}",
            outcome.err()
        );
    }

    #[test]
    fn scan_is_deterministic_across_runs() {
        let fixture = workspace_fixture();
        let first = fixture.scanner().scan(&fixture.root).expect("clean scan");
        let second = fixture.scanner().scan(&fixture.root).expect("clean scan");
        assert_eq!(
            RepoBaselineFacts {
                scanned_at_ms: 0,
                ..first
            },
            RepoBaselineFacts {
                scanned_at_ms: 0,
                ..second
            }
        );
    }

    /// P0-4: `panel-hub` mints `project_<16 hex>`, and `RepoBaselineFacts` carries it back — so the
    /// L1 secret sweep must let it through, or no real project can ever report a baseline.
    #[test]
    fn scan_accepts_a_hub_minted_project_id() {
        let fixture = workspace_fixture();
        let facts = BaselineScanner::new("project_0c79b19a95a84841")
            .with_home_dir(HOME)
            .scan(&fixture.root)
            .expect("a Hub-minted project id is an identifier, not a credential");
        assert_eq!(facts.project_id, "project_0c79b19a95a84841");
    }

    #[test]
    fn scan_rejects_a_directory_that_is_not_a_git_repository() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().canonicalize().expect("canonical temp dir");
        let error = fixtureless_scan(&root);
        assert!(
            matches!(error, BaselineScanError::NotAGitRepository { .. }),
            "unexpected error: {error:?}"
        );
    }

    fn fixtureless_scan(root: &Path) -> BaselineScanError {
        BaselineScanner::new(PROJECT_ID)
            .scan(root)
            .expect_err("a plain directory is not a bound repository")
    }

    // -- workspace root detection & manifest string parsing -------------------

    /// Only a *root* `pnpm-workspace.yaml` makes the repository root an aggregator. A nested one
    /// belongs to that subdirectory's pnpm project and says nothing about the root manifest.
    #[test]
    fn a_nested_pnpm_workspace_file_does_not_hide_the_root_module() {
        let fixture = Fixture::new();
        fixture.write(
            "Cargo.toml",
            "[package]\nname = \"panel\"\nversion = \"0.1.0\"\ndescription = \"the workspace root\"\n",
        );
        fixture.write("src/lib.rs", "pub fn root() {}\n");
        fixture.write("apps/web/pnpm-workspace.yaml", "packages:\n  - \".\"\n");
        fixture.write(
            "apps/web/package.json",
            "{\"name\": \"web\", \"version\": \"0.1.0\"}\n",
        );
        fixture.commit();

        let facts = fixture.scanner().scan(&fixture.root).expect("clean scan");
        let paths: Vec<&str> = facts
            .module_topology
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert!(
            paths.contains(&"<REPO_ROOT>"),
            "a nested pnpm workspace must not hide the root package: {paths:?}"
        );
        assert!(
            paths.contains(&"<REPO_ROOT>/apps/web"),
            "the nested package is still a module: {paths:?}"
        );
    }

    /// A manifest description is free text: it may carry JSON-escaped quotes or a TOML single-
    /// quoted string, and the scan must report the text rather than a fragment up to the first `"`.
    #[test]
    fn scan_reads_escaped_and_single_quoted_manifest_strings() {
        let fixture = Fixture::new();
        fixture.write(
            "Cargo.toml",
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\ndescription = 'a literal \"quoted\" name'\n",
        );
        fixture.write(
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\ndescription = \"the \\\"panel\\\" shell\"\n",
        );
        fixture.write(
            "apps/web/package.json",
            "{\"name\": \"web\", \"version\": \"0.1.0\", \"description\": \"the \\\"panel\\\" console\"}\n",
        );
        fixture.commit();

        let facts = fixture.scanner().scan(&fixture.root).expect("clean scan");
        let summary = |path: &str| {
            facts
                .module_topology
                .iter()
                .find(|entry| entry.path == path)
                .map(|entry| entry.summary.clone())
                .unwrap_or_else(|| panic!("module {path} missing: {:?}", facts.module_topology))
        };
        assert_eq!(
            summary("<REPO_ROOT>"),
            "a literal \"quoted\" name",
            "a TOML single-quoted string is read whole"
        );
        assert_eq!(summary("<REPO_ROOT>/crates/app"), "the \"panel\" shell");
        assert_eq!(summary("<REPO_ROOT>/apps/web"), "the \"panel\" console");
    }

    /// The basic-string escape set the doc promises is really decoded: a `\uXXXX` scalar is one
    /// character, not the literal `u00e9` a partial parser would emit.
    #[test]
    fn a_manifest_description_decodes_toml_unicode_escapes() {
        let fixture = Fixture::new();
        fixture.write(
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\ndescription = \"caf\\u00e9 \\u4e16\"\n",
        );
        fixture.commit();

        let facts = fixture.scanner().scan(&fixture.root).expect("clean scan");
        let summary = facts
            .module_topology
            .iter()
            .find(|entry| entry.path == "<REPO_ROOT>/crates/app")
            .map(|entry| entry.summary.clone())
            .expect("crates/app module");
        assert_eq!(summary, "café 世");
    }

    #[test]
    fn scan_branch_resolves_target_branch_ref_even_when_repo_is_on_another_branch() {
        let fixture = Fixture::new();
        fixture.write(
            "Cargo.toml",
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\n",
        );
        let develop_sha = fixture.commit();

        // Create and switch repo_root to a throwaway branch with a new commit.
        run_git(&fixture.root, &["branch", "develop", &develop_sha]);
        run_git(&fixture.root, &["checkout", "-b", "scratch/wip"]);
        fixture.write("notes.txt", "throwaway\n");
        let wip_sha = fixture.commit();
        assert_ne!(develop_sha, wip_sha);

        let facts = fixture
            .scanner()
            .scan_branch(&fixture.root, Some("develop"))
            .expect("scan develop");
        assert_eq!(facts.head_commit_sha, develop_sha);

        // Missing branch falls back to HEAD.
        let fallback = fixture
            .scanner()
            .scan_branch(&fixture.root, Some("nonexistent-branch"))
            .expect("fallback to HEAD");
        assert_eq!(fallback.head_commit_sha, wip_sha);
    }
}
