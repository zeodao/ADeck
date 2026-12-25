//! Local Stage 2 materializer (`ADR-0015`) and stateless read-only `SpecQuery` runner.
//!
//! Before entering `WaitDecision` (and again when `TicketDAGDraft` is edited before
//! `Approve & Freeze Spec`), `panel-worker` writes:
//!
//! * `.scratch/<brief_id>/spec.md`
//! * `.scratch/<brief_id>/issues/<NN>-<slug>.md` (matching `docs/agents/issue-tracker.md`)
//! * `GLOSSARY.md` updates and `docs/adr/NNNN-*.md` records from [`DomainDocDraft`]
//!
//! All path inputs (`brief_id`, `AdrDraft::filename`) are strictly validated against path
//! traversal (`..`, `/`, `\`, non-`.md`, or symlink escapes outside `docs/adr/` / `.scratch/`).
//!
//! [`SpecQueryRunner`] spawns a fresh, stateless read-only `pi` process (`--print --no-session
//! --tools read,grep,find,ls`) over `repo_root`, extracts `<REPO_ROOT>/...` citations, and
//! runs the resulting [`SpecQueryResult`] through [`Sanitizer::scrub_and_validate`].

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use panel_protocol::{
    AdrDraft, ComparisonReport, DomainDocDraft, GlossaryEntryDraft, RequirementBrief,
    SpecQueryRequest, SpecQueryResult, TicketDAGDraft, TicketDraftItem,
};
use regex::Regex;
use std::sync::LazyLock;
use tokio::process::Command;

use crate::drivers::process_group;
use crate::now_unix_millis;
use crate::sanitizer::{Sanitizer, SanitizerError, SanitizerViolation, REPO_ROOT_PLACEHOLDER};

/// Default timeout for a stateless `SpecQuery` `pi` invocation.
pub const DEFAULT_SPEC_QUERY_TIMEOUT: Duration = Duration::from_secs(120);

/// Built-in read-only tools allowed for `SpecQuery`.
pub const SPEC_QUERY_TOOLS: &str = "read,grep,find,ls";

/// Errors produced by [`spec_materializer`](self) operations.
#[derive(Debug, thiserror::Error)]
pub enum MaterializeError {
    /// A `brief_id` or `AdrDraft.filename` failed path-traversal or format validation.
    #[error("unsafe path component for {field}: {reason}")]
    UnsafePath {
        /// Which field failed validation.
        field: &'static str,
        /// Why it was rejected.
        reason: String,
    },
    /// Filesystem I/O failed.
    #[error("materializer I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Summary of domain documentation files written by [`apply_domain_doc_draft`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppliedDomainDocs {
    /// True when `repo_root/GLOSSARY.md` was created or updated.
    pub glossary_updated: bool,
    /// Paths of ADR files written under `repo_root/docs/adr/`.
    pub adr_paths: Vec<PathBuf>,
}

/// Summary of all Stage 2 artifacts materialized locally into `repo_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedStage2 {
    /// Path to `.scratch/<brief_id>/spec.md`.
    pub spec_path: PathBuf,
    /// Paths to `.scratch/<brief_id>/issues/<NN>-<slug>.md`.
    pub issue_paths: Vec<PathBuf>,
    /// Applied `GLOSSARY.md` and `docs/adr/` updates.
    pub domain_docs: AppliedDomainDocs,
}

/// Validates that `brief_id` is a safe single path segment with no traversal characters.
pub fn validate_brief_id(brief_id: &str) -> Result<(), MaterializeError> {
    validate_single_segment(brief_id, "brief_id")
}

/// Validates that an ADR filename is a safe `.md` filename directly under `docs/adr/`.
///
/// Rejects empty strings, `.`, `..`, any `/` or `\`, hidden dotfiles, and non-`.md` extensions.
pub fn validate_adr_filename(filename: &str) -> Result<(), MaterializeError> {
    validate_single_segment(filename, "adr_draft.filename")?;
    if filename.starts_with('.') {
        return Err(MaterializeError::UnsafePath {
            field: "adr_draft.filename",
            reason: format!("filename {filename:?} must not start with '.'"),
        });
    }
    if !filename.ends_with(".md") || filename == ".md" {
        return Err(MaterializeError::UnsafePath {
            field: "adr_draft.filename",
            reason: format!("filename {filename:?} must end with '.md'"),
        });
    }
    Ok(())
}

fn validate_single_segment(value: &str, field: &'static str) -> Result<(), MaterializeError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed != value {
        return Err(MaterializeError::UnsafePath {
            field,
            reason: "must be non-empty without leading/trailing whitespace".to_string(),
        });
    }
    if value == "." || value == ".." || value.contains("..") {
        return Err(MaterializeError::UnsafePath {
            field,
            reason: format!("path traversal ('..') is forbidden in {value:?}"),
        });
    }
    if value.contains('/') || value.contains('\\') || value.contains('\0') {
        return Err(MaterializeError::UnsafePath {
            field,
            reason: format!("path separators and NUL bytes are forbidden in {value:?}"),
        });
    }
    let mut components = Path::new(value).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(MaterializeError::UnsafePath {
            field,
            reason: format!("must be a single normal path segment: {value:?}"),
        }),
    }
}

/// Ensures `child` stays strictly within `base_dir` (even if `base_dir` already exists on disk).
fn ensure_contained_path(
    base_dir: &Path,
    child_name: &str,
    field: &'static str,
) -> Result<PathBuf, MaterializeError> {
    fs::create_dir_all(base_dir)?;
    let canonical_base = fs::canonicalize(base_dir)?;
    let target = base_dir.join(child_name);
    if target.exists() {
        let canonical_target = fs::canonicalize(&target)?;
        if !canonical_target.starts_with(&canonical_base) {
            return Err(MaterializeError::UnsafePath {
                field,
                reason: format!("target {target:?} escapes base directory {base_dir:?}"),
            });
        }
    } else if target.parent().map(fs::canonicalize).transpose()? != Some(canonical_base) {
        return Err(MaterializeError::UnsafePath {
            field,
            reason: format!("target {target:?} parent does not match {base_dir:?}"),
        });
    }
    Ok(target)
}

/// Converts a ticket title into a deterministic lowercase ASCII slug.
pub fn slugify(title: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "ticket".to_string()
    } else {
        slug
    }
}

/// Returns the deterministic `<NN>-<slug>.md` filename for a ticket at 0-based `index`.
pub fn ticket_issue_filename(index: usize, ticket: &TicketDraftItem) -> String {
    let nn = format!("{:02}", index + 1);
    let slug = slugify(&ticket.title);
    format!("{nn}-{slug}.md")
}

/// Renders `.scratch/<brief_id>/spec.md` deterministically from a [`ComparisonReport`].
pub fn render_spec_markdown(report: &ComparisonReport, brief: Option<&RequirementBrief>) -> String {
    let mut out = String::new();
    let title = brief
        .map(|b| b.title.as_str())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(&report.brief_id);

    let _ = writeln!(out, "# {title} (`{}`)\n", report.brief_id);
    let _ = writeln!(out, "> **Status:** In Progress");
    let _ = writeln!(out, "> **Proposal Round:** {}", report.proposal_round);
    let _ = writeln!(out, "> **Base Commit:** `{}`\n", report.head_commit_sha);

    if let Some(brief) = brief {
        let _ = writeln!(out, "## Goal\n\n{}\n", brief.goal.trim());
        if !brief.constraints.is_empty() {
            let _ = writeln!(out, "### Constraints\n");
            for c in &brief.constraints {
                let _ = writeln!(out, "- {c}");
            }
            out.push('\n');
        }
    }

    let prop = &report.synthesized_proposal;
    let _ = writeln!(out, "## Understanding\n\n{}\n", prop.understanding.trim());

    if !prop.architecture_changes.is_empty() {
        let _ = writeln!(out, "## Architecture Changes\n");
        for item in &prop.architecture_changes {
            let _ = writeln!(out, "- {item}");
        }
        out.push('\n');
    }

    if !prop.interface_and_data_flow.trim().is_empty() {
        let _ = writeln!(
            out,
            "## Interface & Data Flow\n\n{}\n",
            prop.interface_and_data_flow.trim()
        );
    }

    if !prop.ux_or_interaction_design.trim().is_empty() {
        let _ = writeln!(
            out,
            "## UX / Interaction Design\n\n{}\n",
            prop.ux_or_interaction_design.trim()
        );
    }

    if !prop.risks_and_mitigations.is_empty() {
        let _ = writeln!(out, "## Risks & Mitigations\n");
        for rm in &prop.risks_and_mitigations {
            let _ = writeln!(out, "- **{}**: {}", rm.risk, rm.mitigation);
        }
        out.push('\n');
    }

    let _ = writeln!(out, "## Ticket Index\n");
    let _ = writeln!(out, "| # | Ticket | Status | Blocked by |");
    let _ = writeln!(out, "| :-: | :--- | :--- | :--- |");
    for (idx, ticket) in report.execution_plan.tickets.iter().enumerate() {
        let nn = format!("{:02}", idx + 1);
        let filename = ticket_issue_filename(idx, ticket);
        let blocked = if ticket.depends_on.is_empty() {
            "—".to_string()
        } else {
            ticket.depends_on.join(", ")
        };
        let _ = writeln!(
            out,
            "| {nn} | [{filename}](issues/{filename}) (`{}`: {}) | `ready-for-agent` | {blocked} |",
            ticket.ticket_id, ticket.title
        );
    }

    out
}

/// Renders one `.scratch/<brief_id>/issues/<NN>-<slug>.md` file following
/// `docs/agents/issue-tracker.md`.
pub fn render_ticket_markdown(brief_id: &str, index: usize, ticket: &TicketDraftItem) -> String {
    let mut out = String::new();
    let nn = format!("{:02}", index + 1);
    let blocked_by = if ticket.depends_on.is_empty() {
        "—".to_string()
    } else {
        ticket.depends_on.join(", ")
    };

    let _ = writeln!(out, "# {nn}: {}\n", ticket.title);
    let _ = writeln!(out, "**Status:** ready-for-agent");
    let _ = writeln!(out, "**Blocked by:** {blocked_by}");
    let _ = writeln!(out, "**Spec:** `.scratch/{brief_id}/spec.md`");
    let _ = writeln!(out, "**Ticket ID:** `{}`\n", ticket.ticket_id);

    let _ = writeln!(out, "**What to build:**\n{}\n", ticket.objective.trim());

    let _ = writeln!(out, "**Scope & Verification Metadata:**");
    let _ = writeln!(out, "* `owned_paths`:");
    for path in &ticket.owned_paths {
        let _ = writeln!(out, "  * `{path}`");
    }
    if !ticket.shared_readonly_paths.is_empty() {
        let _ = writeln!(out, "* `shared_readonly_paths`:");
        for path in &ticket.shared_readonly_paths {
            let _ = writeln!(out, "  * `{path}`");
        }
    }
    let _ = writeln!(out, "* `verify_cmds`:");
    for cmd in &ticket.verify_cmds {
        let _ = writeln!(out, "  * `{cmd}`");
    }
    out.push('\n');

    let _ = writeln!(out, "**Acceptance Criteria:**");
    for criterion in &ticket.acceptance_criteria {
        let _ = writeln!(out, "- [ ] {criterion}");
    }
    out.push('\n');

    let _ = writeln!(out, "## Comments");
    out
}

/// Writes `.scratch/<brief_id>/spec.md` deterministically.
pub fn materialize_spec(
    repo_root: &Path,
    report: &ComparisonReport,
    brief: Option<&RequirementBrief>,
) -> Result<PathBuf, MaterializeError> {
    validate_brief_id(&report.brief_id)?;
    let scratch_root = repo_root.join(".scratch");
    let brief_dir = ensure_contained_path(&scratch_root, &report.brief_id, "brief_id")?;
    let spec_path = ensure_contained_path(&brief_dir, "spec.md", "brief_id")?;
    let content = render_spec_markdown(report, brief);
    fs::write(&spec_path, content)?;
    Ok(spec_path)
}

/// Syncs a [`TicketDAGDraft`] into `.scratch/<brief_id>/issues/`, removing stale `.md` files
/// and writing current ones deterministically.
pub fn sync_ticket_dag(
    repo_root: &Path,
    dag: &TicketDAGDraft,
) -> Result<Vec<PathBuf>, MaterializeError> {
    validate_brief_id(&dag.brief_id)?;
    let scratch_root = repo_root.join(".scratch");
    let brief_dir = ensure_contained_path(&scratch_root, &dag.brief_id, "brief_id")?;
    let issues_dir = ensure_contained_path(&brief_dir, "issues", "brief_id")?;
    fs::create_dir_all(&issues_dir)?;

    let expected_names: BTreeSet<String> = dag
        .tickets
        .iter()
        .enumerate()
        .map(|(idx, ticket)| ticket_issue_filename(idx, ticket))
        .collect();

    // Remove stale issue markdown files so deleted/renamed tickets never linger on disk.
    for entry in fs::read_dir(&issues_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with(".md") && !expected_names.contains(name) {
                    fs::remove_file(&path)?;
                }
            }
        }
    }

    let mut written = Vec::with_capacity(dag.tickets.len());
    for (idx, ticket) in dag.tickets.iter().enumerate() {
        let filename = ticket_issue_filename(idx, ticket);
        let issue_path = ensure_contained_path(&issues_dir, &filename, "brief_id")?;
        let content = render_ticket_markdown(&dag.brief_id, idx, ticket);
        fs::write(&issue_path, content)?;
        written.push(issue_path);
    }

    Ok(written)
}

/// Applies a [`DomainDocDraft`] to `repo_root/GLOSSARY.md` and `repo_root/docs/adr/NNNN-*.md`.
pub fn apply_domain_doc_draft(
    repo_root: &Path,
    draft: &DomainDocDraft,
) -> Result<AppliedDomainDocs, MaterializeError> {
    let mut applied = AppliedDomainDocs::default();

    if !draft.glossary_updates.is_empty() {
        let glossary_path = repo_root.join("GLOSSARY.md");
        let existing = if glossary_path.exists() {
            fs::read_to_string(&glossary_path)?
        } else {
            "# Domain Glossary (`GLOSSARY.md`)\n".to_string()
        };
        let updated = apply_glossary_updates(&existing, &draft.glossary_updates);
        fs::write(&glossary_path, updated)?;
        applied.glossary_updated = true;
    }

    if !draft.adr_drafts.is_empty() {
        let adr_dir = repo_root.join("docs").join("adr");
        for adr in &draft.adr_drafts {
            validate_adr_filename(&adr.filename)?;
            let adr_path = ensure_contained_path(&adr_dir, &adr.filename, "adr_draft.filename")?;
            let content = render_adr_markdown(adr);
            fs::write(&adr_path, content)?;
            applied.adr_paths.push(adr_path);
        }
    }

    Ok(applied)
}

/// Materializes `spec.md`, `issues/*.md`, and a `domain-doc-draft.md` preview strictly under
/// gitignored `repo_root/.scratch/<brief_id>/`, leaving tracked `GLOSSARY.md` and `docs/adr/`
/// in `repo_root` untouched (`ADR-0016`).
pub fn materialize_stage2_artifacts(
    repo_root: &Path,
    report: &ComparisonReport,
    brief: Option<&RequirementBrief>,
) -> Result<MaterializedStage2, MaterializeError> {
    let spec_path = materialize_spec(repo_root, report, brief)?;
    let issue_paths = sync_ticket_dag(repo_root, &report.execution_plan)?;
    if let Some(draft) = &report.domain_doc_draft {
        let scratch_root = repo_root.join(".scratch");
        let brief_dir = ensure_contained_path(&scratch_root, &report.brief_id, "brief_id")?;
        let draft_path = ensure_contained_path(&brief_dir, "domain-doc-draft.md", "brief_id")?;
        fs::write(
            &draft_path,
            render_domain_doc_draft_markdown(&report.brief_id, draft),
        )?;
    }
    Ok(MaterializedStage2 {
        spec_path,
        issue_paths,
        domain_docs: AppliedDomainDocs::default(),
    })
}

/// Updates the `> **Status:** ...` banner in `repo_root/.scratch/<brief_id>/spec.md`.
/// Returns `Ok(false)` when the file does not exist.
pub fn mark_scratch_spec_status(
    repo_root: &Path,
    brief_id: &str,
    status: &str,
) -> Result<bool, MaterializeError> {
    validate_brief_id(brief_id)?;
    let scratch_root = repo_root.join(".scratch");
    let brief_dir = ensure_contained_path(&scratch_root, brief_id, "brief_id")?;
    let spec_path = ensure_contained_path(&brief_dir, "spec.md", "brief_id")?;
    if !spec_path.is_file() {
        return Ok(false);
    }
    let existing = fs::read_to_string(&spec_path)?;
    let banner = format!("> **Status:** {}", status.trim());
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    if let Some(idx) = lines
        .iter()
        .position(|line| line.starts_with("> **Status:**"))
    {
        lines[idx] = banner;
    } else if !lines.is_empty() {
        lines.insert(1, banner);
    } else {
        lines.push(banner);
    }
    let mut updated = lines.join("\n");
    if existing.ends_with('\n') || !updated.ends_with('\n') {
        updated.push('\n');
    }
    fs::write(&spec_path, updated)?;
    Ok(true)
}

/// Updates the `> **Status:** ...` banner in `repo_root/.scratch/<brief_id>/spec.md`, creating
/// the status-bearing `spec.md` when `.scratch/<brief_id>/` already exists without one (`ADR-0024`).
/// Returns `Ok(false)` when neither `spec.md` nor `.scratch/<brief_id>/` exists.
pub fn ensure_scratch_spec_status(
    repo_root: &Path,
    brief_id: &str,
    status: &str,
) -> Result<bool, MaterializeError> {
    if mark_scratch_spec_status(repo_root, brief_id, status)? {
        return Ok(true);
    }
    validate_brief_id(brief_id)?;
    let scratch_root = repo_root.join(".scratch");
    let brief_dir = ensure_contained_path(&scratch_root, brief_id, "brief_id")?;
    if !brief_dir.is_dir() {
        return Ok(false);
    }
    let spec_path = ensure_contained_path(&brief_dir, "spec.md", "brief_id")?;
    let content = format!("# {brief_id}\n\n> **Status:** {}\n", status.trim());
    fs::write(&spec_path, content)?;
    Ok(true)
}

fn render_domain_doc_draft_markdown(brief_id: &str, draft: &DomainDocDraft) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Domain Doc Draft (`{brief_id}`)\n");
    let _ = writeln!(
        out,
        "> Preview only — applied and committed inside the isolated Stage 3 IntegrationWorktree.\n"
    );
    if !draft.glossary_updates.is_empty() {
        let _ = writeln!(out, "## Glossary Updates\n");
        for entry in &draft.glossary_updates {
            let section = entry.section.as_deref().unwrap_or("Domain Terms");
            let _ = writeln!(
                out,
                "- **{}** (section `{}`): {}",
                entry.term, section, entry.definition
            );
        }
        out.push('\n');
    }
    if !draft.adr_drafts.is_empty() {
        let _ = writeln!(out, "## ADR Drafts\n");
        for adr in &draft.adr_drafts {
            let _ = writeln!(out, "### {} (`docs/adr/{}`)\n", adr.title, adr.filename);
            let _ = writeln!(out, "- Status: {}", adr.status);
            let _ = writeln!(out, "- Context: {}", adr.context);
            let _ = writeln!(out, "- Decision: {}\n", adr.decision);
        }
    }
    out
}

fn escape_table_cell(text: &str) -> String {
    text.replace('\r', "")
        .replace('\n', " ")
        .replace('|', "\\|")
        .trim()
        .to_string()
}

fn extract_table_term(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') {
        return None;
    }
    let first_col = trimmed.split('|').nth(1)?.trim();
    let unbolded = first_col
        .strip_prefix("**")
        .and_then(|s| s.strip_suffix("**"))
        .unwrap_or(first_col)
        .trim();
    if unbolded.is_empty() || unbolded.eq_ignore_ascii_case("Term") || unbolded.starts_with(':') {
        return None;
    }
    Some(unbolded.to_string())
}

fn format_glossary_row(entry: &GlossaryEntryDraft, columns: usize) -> String {
    let term = escape_table_cell(&entry.term);
    let def = escape_table_cell(&entry.definition);
    if columns >= 3 {
        format!("| **{term}** | `{term}` | {def} |")
    } else {
        format!("| **{term}** | {def} |")
    }
}

fn count_table_columns(header_line: &str) -> usize {
    let trimmed = header_line.trim().trim_matches('|');
    trimmed.split('|').count().max(2)
}

fn apply_glossary_updates(existing: &str, updates: &[GlossaryEntryDraft]) -> String {
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();

    for entry in updates {
        let target_term = escape_table_cell(&entry.term);
        if target_term.is_empty() {
            continue;
        }

        // 1. Update in-place if the term already exists in any markdown table.
        if let Some(idx) = lines.iter().position(|line| {
            extract_table_term(line)
                .map(|t| t.eq_ignore_ascii_case(&target_term))
                .unwrap_or(false)
        }) {
            let cols = count_table_columns(&lines[idx]);
            lines[idx] = format_glossary_row(entry, cols);
            continue;
        }

        // 2. If a matching section heading exists and has a table, append at the end of that table.
        let inserted = if let Some(section) = entry
            .section
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let section_lower = section.to_ascii_lowercase();
            if let Some(heading_idx) = lines.iter().position(|l| {
                l.trim_start().starts_with("## ") && l.to_ascii_lowercase().contains(&section_lower)
            }) {
                let mut table_end = None;
                let mut cols = 2;
                let mut i = heading_idx + 1;
                while i < lines.len() {
                    let trimmed = lines[i].trim();
                    if trimmed.starts_with("## ") {
                        break;
                    }
                    if trimmed.starts_with('|') {
                        cols = count_table_columns(trimmed);
                        table_end = Some(i);
                    }
                    i += 1;
                }
                if let Some(end_idx) = table_end {
                    lines.insert(end_idx + 1, format_glossary_row(entry, cols));
                    true
                } else {
                    let insert_at = i;
                    lines.insert(insert_at, String::new());
                    lines.insert(insert_at + 1, "| Term | Definition |".to_string());
                    lines.insert(insert_at + 2, "| :--- | :--- |".to_string());
                    lines.insert(insert_at + 3, format_glossary_row(entry, 2));
                    true
                }
            } else {
                false
            }
        } else {
            false
        };

        if !inserted {
            // 3. Append a new section or append to the "Domain Terms" table.
            let heading = entry
                .section
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Domain Terms");
            if !lines.is_empty() && !lines.last().is_some_and(String::is_empty) {
                lines.push(String::new());
            }
            lines.push(format!("## {heading}"));
            lines.push(String::new());
            lines.push("| Term | Definition |".to_string());
            lines.push("| :--- | :--- |".to_string());
            lines.push(format_glossary_row(entry, 2));
        }
    }

    let mut result = lines.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

fn render_adr_markdown(adr: &AdrDraft) -> String {
    let mut out = String::new();
    let status = if adr.status.trim().is_empty() {
        "proposed"
    } else {
        adr.status.trim()
    };
    let _ = writeln!(out, "# {}\n", adr.title.trim());
    let _ = writeln!(out, "- Status: {status}\n");
    let _ = writeln!(out, "## Context\n\n{}\n", adr.context.trim());
    let _ = writeln!(out, "## Decision\n\n{}\n", adr.decision.trim());
    if !adr.consequences.is_empty() {
        let _ = writeln!(out, "## Consequences\n");
        for item in &adr.consequences {
            let _ = writeln!(out, "- {item}");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Stateless SpecQuery runner
// ---------------------------------------------------------------------------

/// Errors produced by [`SpecQueryRunner`].
#[derive(Debug, thiserror::Error)]
pub enum SpecQueryError {
    /// The request failed path-traversal or input validation.
    #[error("invalid SpecQuery request: {0}")]
    InvalidRequest(String),
    /// Spawning or waiting on `pi` failed.
    #[error("SpecQuery process I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// `pi` did not finish within the configured timeout.
    #[error("SpecQuery timed out after {0:?}")]
    TimedOut(Duration),
    /// `pi` exited with a non-zero status.
    #[error("SpecQuery pi process exited with {status}: {stderr}")]
    ProcessFailed {
        /// Exit code, or `-1` if terminated by signal.
        status: i32,
        /// Sanitized stderr output.
        stderr: String,
    },
    /// `pi` produced an empty answer.
    #[error("SpecQuery pi process returned an empty answer")]
    EmptyAnswer,
    /// `Sanitizer` rejected the answer (e.g. secret, private IP, or `>15`-line code block).
    #[error("SpecQuery output failed sanitizer check with {} violation(s)", .0.len())]
    SanitizerRejected(Vec<SanitizerViolation>),
    /// Serialization error inside `Sanitizer`.
    #[error("SpecQuery sanitizer serialization failed: {0}")]
    SanitizerSerde(#[from] serde_json::Error),
}

impl From<MaterializeError> for SpecQueryError {
    fn from(err: MaterializeError) -> Self {
        SpecQueryError::InvalidRequest(err.to_string())
    }
}

/// Runs a stateless, read-only `pi` session (`--tools read,grep,find,ls`) over `repo_root` and
/// `.scratch/<brief_id>/`, returning a sanitized [`SpecQueryResult`].
#[derive(Debug, Clone)]
pub struct SpecQueryRunner {
    pi_binary_path: PathBuf,
    timeout: Duration,
    sandbox_mode: crate::sandbox::SandboxMode,
    sandbox_writable_paths: Vec<PathBuf>,
    project_id: String,
    worktrees_dir: PathBuf,
}

impl SpecQueryRunner {
    /// Creates a runner pointing at `pi_binary_path` with [`DEFAULT_SPEC_QUERY_TIMEOUT`].
    pub fn new(pi_binary_path: impl Into<PathBuf>) -> Self {
        Self {
            pi_binary_path: pi_binary_path.into(),
            timeout: DEFAULT_SPEC_QUERY_TIMEOUT,
            sandbox_mode: crate::sandbox::SandboxMode::Off,
            sandbox_writable_paths: Vec::new(),
            project_id: String::new(),
            worktrees_dir: PathBuf::from("/tmp"),
        }
    }

    /// Overrides the per-query timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Configures Landlock sandbox wrapping for stateless `SpecQuery` subprocesses.
    pub fn with_sandbox(
        mut self,
        mode: crate::sandbox::SandboxMode,
        writable_paths: Vec<PathBuf>,
        project_id: impl Into<String>,
        worktrees_dir: impl Into<PathBuf>,
    ) -> Self {
        self.sandbox_mode = mode;
        self.sandbox_writable_paths = writable_paths;
        self.project_id = project_id.into();
        self.worktrees_dir = worktrees_dir.into();
        self
    }

    /// Builds the prompt sent to the stateless read-only `pi` session.
    pub fn build_prompt(request: &SpecQueryRequest) -> String {
        format!(
            "{zh_rule}\n\n\
             You are a stateless, read-only specification assistant.\n\
             Inspect `.scratch/{brief_id}/spec.md`, `.scratch/{brief_id}/issues/`, `.scratch/{brief_id}/domain-doc-draft.md`, `GLOSSARY.md`, and `docs/adr/` in this repository.\n\
             Answer the question concisely in Simplified Chinese Markdown and cite relevant `<REPO_ROOT>/...` file paths.\n\n\
             Question:\n{question}",
            zh_rule = crate::stage2_grill_runner::MANDATORY_ZH_CN_PROMPT_RULE,
            brief_id = request.brief_id,
            question = request.question.trim()
        )
    }

    /// Builds a sanitized [`SpecQueryResult`] carrying a structured `error` when query execution
    /// fails so the console clears its spinner cleanly (`ADR-0017`).
    pub fn error_result(
        sanitizer: &Sanitizer,
        query_id: &str,
        request: &SpecQueryRequest,
        error: &str,
    ) -> SpecQueryResult {
        SpecQueryResult {
            query_id: query_id.to_string(),
            brief_id: request.brief_id.clone(),
            question: sanitizer.scrub_str(&request.question),
            answer: String::new(),
            cited_files: Vec::new(),
            answered_at_ms: now_unix_millis(),
            error: Some(sanitizer.scrub_str(error)),
        }
    }

    /// Executes a single stateless read-only `pi` query and returns a sanitized [`SpecQueryResult`].
    pub async fn run_query(
        &self,
        repo_root: &Path,
        sanitizer: &Sanitizer,
        query_id: &str,
        request: &SpecQueryRequest,
    ) -> Result<SpecQueryResult, SpecQueryError> {
        validate_brief_id(&request.brief_id)?;
        if request.question.trim().is_empty() {
            return Err(SpecQueryError::InvalidRequest(
                "question must not be empty".to_string(),
            ));
        }

        let prompt = Self::build_prompt(request);
        let raw_args = vec![
            std::ffi::OsString::from("--print"),
            std::ffi::OsString::from("--no-session"),
            std::ffi::OsString::from("--tools"),
            std::ffi::OsString::from(SPEC_QUERY_TOOLS),
            std::ffi::OsString::from(&prompt),
        ];
        let mut sandbox_spec = crate::sandbox::ManagedSandboxSpec::new(
            self.sandbox_mode,
            repo_root.to_path_buf(),
            self.worktrees_dir.clone(),
            if self.project_id.is_empty() {
                "spec-query"
            } else {
                &self.project_id
            },
            Some(request.brief_id.clone()),
        );
        sandbox_spec.extra_writable_paths = self.sandbox_writable_paths.clone();
        let (program, args) = crate::sandbox::wrap_command(
            Some(&sandbox_spec),
            self.pi_binary_path.as_os_str(),
            &raw_args,
        )
        .map_err(|err| SpecQueryError::Io(std::io::Error::other(err.to_string())))?;

        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(repo_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let child = command.spawn()?;
        let pid = child.id();
        let output = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(res) => res?,
            Err(_) => {
                if let Some(pid) = pid {
                    process_group::terminate_process_group(pid);
                }
                return Err(SpecQueryError::TimedOut(self.timeout));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SpecQueryError::ProcessFailed {
                status: output.status.code().unwrap_or(-1),
                stderr: sanitizer.scrub_str(&stderr).trim().to_string(),
            });
        }

        let raw_stdout = String::from_utf8_lossy(&output.stdout);
        let scrubbed_answer = sanitizer.scrub_str(raw_stdout.trim());
        if scrubbed_answer.is_empty() {
            return Err(SpecQueryError::EmptyAnswer);
        }

        let cited_files = extract_cited_files(&scrubbed_answer, &request.brief_id);

        let mut result = SpecQueryResult {
            query_id: query_id.to_string(),
            brief_id: request.brief_id.clone(),
            question: sanitizer.scrub_str(&request.question),
            answer: scrubbed_answer,
            cited_files,
            answered_at_ms: now_unix_millis(),
            error: None,
        };

        if let Err(err) = sanitizer.scrub_and_validate(&mut result) {
            return match err {
                SanitizerError::Violations(v) => Err(SpecQueryError::SanitizerRejected(v)),
                SanitizerError::Serde(e) => Err(SpecQueryError::SanitizerSerde(e)),
            };
        }

        Ok(result)
    }
}

/// Extracts and normalizes cited repository file paths from a scrubbed answer.
pub fn extract_cited_files(scrubbed_answer: &str, brief_id: &str) -> Vec<String> {
    static REPO_CITE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:<REPO_ROOT>/|\.scratch/|docs/adr/|GLOSSARY\.md)[^\s\)\]\x22'`,;<>]*")
            .expect("valid citation regex")
    });

    let mut seen = BTreeSet::new();
    let mut cited = Vec::new();
    let scratch_prefix = format!(".scratch/{brief_id}/");

    for mat in REPO_CITE_RE.find_iter(scrubbed_answer) {
        let mut path = mat.as_str().trim_end_matches('.').to_string();
        if let Some(colon_idx) = path.rfind(':') {
            let after = &path[colon_idx + 1..];
            if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
                path.truncate(colon_idx);
            }
        }
        let normalized = if path.starts_with(REPO_ROOT_PLACEHOLDER) {
            path
        } else if path.starts_with(&scratch_prefix)
            || path.starts_with("docs/adr/")
            || path == "GLOSSARY.md"
        {
            format!("{REPO_ROOT_PLACEHOLDER}/{path}")
        } else {
            continue;
        };

        if seen.insert(normalized.clone()) {
            cited.push(normalized);
        }
    }

    cited
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sanitizer::SanitizerConfig;
    use panel_protocol::{EstimatedScope, ProposalBody, ScopeComplexity, STAGE2_SCHEMA_VERSION};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn sample_proposal() -> ProposalBody {
        ProposalBody {
            understanding: "Materialize Stage 2 artifacts locally.".to_string(),
            architecture_changes: vec!["Add spec_materializer module".to_string()],
            interface_and_data_flow: "Worker -> .scratch/<brief_id>/".to_string(),
            ux_or_interaction_design: "SpecStudio queries SpecQuery".to_string(),
            assumptions: vec![],
            risks_and_mitigations: vec![],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Small,
                modules_touched: vec!["<REPO_ROOT>/crates/panel-worker".to_string()],
                estimated_ticket_count: 2,
            },
        }
    }

    fn sample_report(brief_id: &str) -> ComparisonReport {
        ComparisonReport {
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "proj-1".to_string(),
            brief_id: brief_id.to_string(),
            proposal_round: 1,
            parent_round: None,
            head_commit_sha: "abc1234".to_string(),
            fast_track: true,
            degraded_single_proposal: false,
            worker_proposal: sample_proposal(),
            mcp_proposal: None,
            reality_checks: vec![],
            mcp_steelman_strengths: vec![],
            adopted_from_mcp: vec![],
            rejected_from_mcp: vec![],
            synthesized_proposal: sample_proposal(),
            execution_plan: TicketDAGDraft {
                brief_id: brief_id.to_string(),
                tickets: vec![
                    TicketDraftItem {
                        ticket_id: "01".to_string(),
                        title: "Contract Types".to_string(),
                        objective: "Add protocol types.".to_string(),
                        depends_on: vec![],
                        owned_paths: vec!["crates/panel-protocol/src/domain.rs".to_string()],
                        shared_readonly_paths: vec![],
                        verify_cmds: vec!["cargo test -p panel-protocol".to_string()],
                        acceptance_criteria: vec!["Schemas export cleanly".to_string()],
                    },
                    TicketDraftItem {
                        ticket_id: "02".to_string(),
                        title: "Worker Materializer".to_string(),
                        objective: "Write spec and issues.".to_string(),
                        depends_on: vec!["01".to_string()],
                        owned_paths: vec![
                            "crates/panel-worker/src/spec_materializer.rs".to_string()
                        ],
                        shared_readonly_paths: vec![
                            "crates/panel-protocol/src/domain.rs".to_string()
                        ],
                        verify_cmds: vec![
                            "cargo test -p panel-worker spec_materializer::".to_string()
                        ],
                        acceptance_criteria: vec![
                            "Writes spec.md".to_string(),
                            "Writes issues/*.md".to_string(),
                        ],
                    },
                ],
            },
            open_questions: vec![],
            domain_doc_draft: Some(DomainDocDraft {
                glossary_updates: vec![GlossaryEntryDraft {
                    term: "Spec Query".to_string(),
                    definition: "Stateless read-only pi session over local spec files.".to_string(),
                    section: Some("Stage 1 & Stage 2 Artifacts".to_string()),
                }],
                adr_drafts: vec![AdrDraft {
                    filename: "0016-spec-query.md".to_string(),
                    title: "ADR 0016 — Stateless SpecQuery".to_string(),
                    status: "accepted".to_string(),
                    context: "Commander wants on-demand summaries.".to_string(),
                    decision: "Spawn fresh read-only pi.".to_string(),
                    consequences: vec!["No persistent session state.".to_string()],
                }],
            }),
        }
    }

    #[test]
    fn materialize_spec_and_issues_follow_issue_tracker_format() {
        let dir = TempDir::new().unwrap();
        let report = sample_report("implement-flow-parity");
        let brief = RequirementBrief {
            project_id: "proj-1".to_string(),
            brief_id: "implement-flow-parity".to_string(),
            title: "Implement Flow Parity".to_string(),
            goal: "Align Stage 2 and Stage 3.".to_string(),
            target_modules: vec![],
            constraints: vec!["No unsafe code".to_string()],
            fast_track: true,
            created_at_ms: 0,
        };

        let materialized = materialize_stage2_artifacts(dir.path(), &report, Some(&brief)).unwrap();

        let spec = fs::read_to_string(&materialized.spec_path).unwrap();
        assert!(spec.contains("# Implement Flow Parity (`implement-flow-parity`)"));
        assert!(spec.contains("> **Status:** In Progress"));
        assert!(spec.contains("## Ticket Index"));
        assert!(spec.contains("issues/01-contract-types.md"));
        assert!(spec.contains("issues/02-worker-materializer.md"));
        assert!(
            !dir.path().join("GLOSSARY.md").exists(),
            "Stage 2 materialization must not dirty tracked GLOSSARY.md in repo_root"
        );
        assert!(
            !dir.path().join("docs/adr/0016-spec-query.md").exists(),
            "Stage 2 materialization must not write tracked docs/adr in repo_root"
        );
        let preview = fs::read_to_string(
            dir.path()
                .join(".scratch/implement-flow-parity/domain-doc-draft.md"),
        )
        .unwrap();
        assert!(preview.contains("Spec Query"));
        assert!(preview.contains("0016-spec-query.md"));

        assert!(mark_scratch_spec_status(dir.path(), "implement-flow-parity", "Merged").unwrap());
        let merged_spec = fs::read_to_string(&materialized.spec_path).unwrap();
        assert!(merged_spec.contains("> **Status:** Merged"));

        assert_eq!(materialized.issue_paths.len(), 2);
        let issue2 = fs::read_to_string(&materialized.issue_paths[1]).unwrap();
        assert!(issue2.contains("# 02: Worker Materializer"));
        assert!(issue2.contains("**Status:** ready-for-agent"));
        assert!(issue2.contains("**Blocked by:** 01"));
        assert!(issue2.contains("* `owned_paths`:"));
        assert!(issue2.contains("* `verify_cmds`:"));
        assert!(issue2.contains("- [ ] Writes spec.md"));
        assert!(issue2.contains("## Comments"));
    }

    #[test]
    fn sync_ticket_dag_removes_stale_issue_files() {
        let dir = TempDir::new().unwrap();
        let mut dag = sample_report("brief-sync").execution_plan;
        let first = sync_ticket_dag(dir.path(), &dag).unwrap();
        assert_eq!(first.len(), 2);
        assert!(first[1].exists());

        dag.tickets.pop();
        let second = sync_ticket_dag(dir.path(), &dag).unwrap();
        assert_eq!(second.len(), 1);
        assert!(first[0].exists());
        assert!(!first[1].exists(), "stale issue file must be removed");
    }

    #[test]
    fn domain_doc_draft_updates_glossary_cleanly_and_writes_adr() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("GLOSSARY.md"),
            "# Domain Glossary\n\n## Stage 1 & Stage 2 Artifacts\n\n| Term | Canonical Code / Wire Symbol | Definition |\n| :--- | :--- | :--- |\n| **Spec Query** | `SpecQuery` | Old definition. |\n",
        )
        .unwrap();

        let draft = DomainDocDraft {
            glossary_updates: vec![
                GlossaryEntryDraft {
                    term: "Spec Query".to_string(),
                    definition: "Updated stateless read-only pi session.".to_string(),
                    section: Some("Stage 1 & Stage 2 Artifacts".to_string()),
                },
                GlossaryEntryDraft {
                    term: "Domain Doc Draft".to_string(),
                    definition: "Drafted glossary and ADR updates.".to_string(),
                    section: Some("Stage 1 & Stage 2 Artifacts".to_string()),
                },
            ],
            adr_drafts: vec![AdrDraft {
                filename: "0016-test-adr.md".to_string(),
                title: "ADR 0016 — Test".to_string(),
                status: "accepted".to_string(),
                context: "Context here.".to_string(),
                decision: "Decision here.".to_string(),
                consequences: vec!["Clean docs.".to_string()],
            }],
        };

        let applied = apply_domain_doc_draft(dir.path(), &draft).unwrap();
        assert!(applied.glossary_updated);
        assert_eq!(applied.adr_paths.len(), 1);

        let glossary = fs::read_to_string(dir.path().join("GLOSSARY.md")).unwrap();
        assert!(glossary.contains("Updated stateless read-only pi session."));
        assert!(!glossary.contains("Old definition."));
        assert!(glossary.contains(
            "| **Domain Doc Draft** | `Domain Doc Draft` | Drafted glossary and ADR updates. |"
        ));

        let adr = fs::read_to_string(&applied.adr_paths[0]).unwrap();
        assert!(adr.contains("# ADR 0016 — Test"));
        assert!(adr.contains("- Status: accepted"));
    }

    #[test]
    fn path_traversal_is_rejected_for_brief_id_and_adr_filename() {
        let dir = TempDir::new().unwrap();
        for bad_brief in ["", "../escape", "a/b", "a\\b", ".", ".."] {
            assert!(
                validate_brief_id(bad_brief).is_err(),
                "expected {bad_brief:?} to be rejected"
            );
            let dag = TicketDAGDraft {
                brief_id: bad_brief.to_string(),
                tickets: vec![],
            };
            assert!(sync_ticket_dag(dir.path(), &dag).is_err());
        }

        for bad_adr in [
            "",
            "../0016.md",
            "sub/0016.md",
            "sub\\0016.md",
            "0016.txt",
            ".hidden.md",
            ".md",
            "..",
        ] {
            assert!(
                validate_adr_filename(bad_adr).is_err(),
                "expected {bad_adr:?} to be rejected"
            );
            let draft = DomainDocDraft {
                glossary_updates: vec![],
                adr_drafts: vec![AdrDraft {
                    filename: bad_adr.to_string(),
                    title: "Bad".to_string(),
                    status: "proposed".to_string(),
                    context: "c".to_string(),
                    decision: "d".to_string(),
                    consequences: vec![],
                }],
            };
            assert!(apply_domain_doc_draft(dir.path(), &draft).is_err());
        }
    }

    fn write_mock_pi(dir: &Path, script_body: &str) -> PathBuf {
        let script = dir.join("mock-pi.sh");
        fs::write(
            &script,
            format!("#!/usr/bin/env bash\nset -euo pipefail\n{script_body}\n"),
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[tokio::test]
    async fn spec_query_runner_invokes_readonly_pi_and_scrubs_output() {
        let dir = TempDir::new().unwrap();
        let repo_root = dir.path().join("repo");
        let home_dir = dir.path().join("home");
        fs::create_dir_all(repo_root.join(".scratch/implement-flow-parity/issues")).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let args_log = dir.path().join("args.log");
        let mock_pi = write_mock_pi(
            dir.path(),
            &format!(
                "printf '%s\\n' \"$@\" > \"{}\"\n\
                 printf 'Summary from {}/GLOSSARY.md and .scratch/implement-flow-parity/spec.md:12.\\n'",
                args_log.display(),
                repo_root.display()
            ),
        );

        let sanitizer =
            Sanitizer::new(SanitizerConfig::new(&repo_root, &home_dir).with_enabled(true));
        let runner = SpecQueryRunner::new(&mock_pi);
        let req = SpecQueryRequest {
            brief_id: "implement-flow-parity".to_string(),
            proposal_round: Some(1),
            question: "Summarize the plan".to_string(),
        };

        let result = runner
            .run_query(&repo_root, &sanitizer, "q-1", &req)
            .await
            .unwrap();

        assert_eq!(result.query_id, "q-1");
        assert_eq!(result.brief_id, "implement-flow-parity");
        assert!(!result.answer.contains(&repo_root.display().to_string()));
        assert!(result.answer.contains("<REPO_ROOT>/GLOSSARY.md"));
        assert_eq!(
            result.cited_files,
            vec![
                "<REPO_ROOT>/GLOSSARY.md".to_string(),
                "<REPO_ROOT>/.scratch/implement-flow-parity/spec.md".to_string(),
            ]
        );

        let recorded_args = fs::read_to_string(&args_log).unwrap();
        assert!(recorded_args.contains("--print"));
        assert!(recorded_args.contains("--no-session"));
        assert!(recorded_args.contains("--tools"));
        assert!(recorded_args.contains("read,grep,find,ls"));
    }

    #[tokio::test]
    async fn spec_query_runner_rejects_secret_or_private_ip_leaks() {
        let dir = TempDir::new().unwrap();
        let repo_root = dir.path().join("repo");
        let home_dir = dir.path().join("home");
        fs::create_dir_all(&repo_root).unwrap();
        fs::create_dir_all(&home_dir).unwrap();

        let mock_pi = write_mock_pi(
            dir.path(),
            "printf 'Connect to 10.20.30.40 with ghp_1234567890abcdef1234567890abcdef1234\\n'",
        );

        let sanitizer =
            Sanitizer::new(SanitizerConfig::new(&repo_root, &home_dir).with_enabled(true));
        let runner = SpecQueryRunner::new(&mock_pi);
        let req = SpecQueryRequest {
            brief_id: "implement-flow-parity".to_string(),
            proposal_round: Some(1),
            question: "Summarize".to_string(),
        };

        let err = runner
            .run_query(&repo_root, &sanitizer, "q-2", &req)
            .await
            .unwrap_err();
        assert!(
            matches!(err, SpecQueryError::SanitizerRejected(_)),
            "expected SanitizerRejected, got {err:?}"
        );
    }
}
