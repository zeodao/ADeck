//! Three-layer deterministic outbound `Sanitizer` (GLOSSARY §5).
//!
//! Every payload that leaves the Work PC — or that `pi-panel-bridge` submits through
//! `local_ipc` — passes through [`Sanitizer::scrub_and_validate`]. The three layers run over the
//! payload's `serde_json::Value` tree so each string leaf is inspected together with its exact
//! JSON `field_path` (e.g. `comparison_report.rejected_from_mcp[0].evidence_summary`).
//!
//! * **L2 normalization (always applied, in place)** — occurrences of [`SanitizerConfig::repo_root`]
//!   become `<REPO_ROOT>` and occurrences of [`SanitizerConfig::home_dir`] become `<HOME>`, for
//!   every nested string of any `Serialize + DeserializeOwned` payload. `repo_root` is rewritten
//!   first so a repository living under the home directory keeps its more specific placeholder.
//! * **L1 blocking** — AWS/OpenAI/Anthropic/GitHub credentials, PEM private keys, URL basic-auth
//!   credentials, `.env` secret assignments, and high-entropy tokens become
//!   [`SanitizerViolation::SecretDetected`].
//! * **L2 blocking** — RFC1918 IPv4 addresses (loopback `127.0.0.0/8` excepted) and corporate
//!   internal domains (`*.internal`, `*.corp`, `*.local`) become
//!   [`SanitizerViolation::PrivateNetworkLeak`].
//! * **L3 blocking** — a run of more than [`SanitizerConfig::max_impl_lines`] contiguous
//!   implementation lines inside a `{ … }` body that contains control flow becomes
//!   [`SanitizerViolation::ImplementationCodeBlock`]; pure public contract signatures
//!   (`trait`/`struct`/`enum`/`interface`/`type`/bodiless `fn`) may be arbitrarily long.
//!
//! # Known heuristics (deterministic, documented on purpose)
//!
//! * A string that matches a named L1 rule reports that rule and skips the high-entropy sweep, so
//!   one field reports one credential kind instead of stacking near-duplicates.
//! * Lower-case hex content hashes (git SHAs, checksums) and canonical UUIDs are excluded from
//!   the high-entropy sweep: they are high entropy but public by design, and `RepoBaselineFacts`
//!   carries a `HEAD` SHA.
//! * Credential candidates never span path/URL separators, so hostnames and file paths are not
//!   mistaken for opaque tokens.
//! * L3 counts implementation lines inside a brace body and requires at least one control-flow
//!   marker in the run, so a long `struct`/`trait`/`interface` body passes while a long function
//!   body does not. `for<'a>` bounds and `name?:` optional members are contract syntax and are not
//!   counted as control flow.

use std::path::PathBuf;
use std::sync::LazyLock;

use panel_protocol::{ViolationEntry, ViolationSource};
use regex::Regex;
use serde::{de::DeserializeOwned, Serialize};

/// Default `max_impl_lines`: a run of 16+ implementation lines is blocked.
pub const DEFAULT_MAX_IMPL_LINES: usize = 15;

/// Placeholder that replaces the bound repository's absolute path.
pub const REPO_ROOT_PLACEHOLDER: &str = "<REPO_ROOT>";

/// Placeholder that replaces the developer's home directory.
pub const HOME_PLACEHOLDER: &str = "<HOME>";

/// Deterministic sanitizer settings; they are fixed per bound project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizerConfig {
    /// Absolute path of the bound repository, rewritten to `<REPO_ROOT>`.
    pub repo_root: PathBuf,
    /// Absolute path of the developer's home directory, rewritten to `<HOME>`.
    pub home_dir: PathBuf,
    /// Maximum number of contiguous implementation lines inside one brace body.
    pub max_impl_lines: usize,
}

impl SanitizerConfig {
    /// Builds a config with the default [`DEFAULT_MAX_IMPL_LINES`] L3 threshold.
    pub fn new(repo_root: impl Into<PathBuf>, home_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            home_dir: home_dir.into(),
            max_impl_lines: DEFAULT_MAX_IMPL_LINES,
        }
    }

    /// Overrides the L3 threshold.
    pub fn with_max_impl_lines(mut self, max_impl_lines: usize) -> Self {
        self.max_impl_lines = max_impl_lines;
        self
    }
}

/// One blocking finding. The variant names are the wire contract used by `local_ipc`'s `422`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SanitizerViolation {
    /// L1: a credential, private key, basic-auth URL, `.env` assignment, or high-entropy token.
    SecretDetected {
        /// Exact JSON path of the offending string.
        field_path: String,
        /// Stable machine-readable L1 rule name, e.g. `aws_access_key`.
        rule_name: String,
        /// Prefix-only preview; never the whole secret.
        redacted_preview: String,
    },
    /// L2: an RFC1918 address or a corporate internal domain.
    PrivateNetworkLeak {
        /// Exact JSON path of the offending string.
        field_path: String,
        /// The matched host or IP, as it appeared.
        matched_host_or_ip: String,
    },
    /// L3: a control-flow implementation block longer than the configured threshold.
    ImplementationCodeBlock {
        /// Exact JSON path of the offending string.
        field_path: String,
        /// Number of contiguous implementation lines in the block.
        line_count: usize,
        /// First line of the block, trimmed and truncated.
        snippet_head: String,
    },
}

impl SanitizerViolation {
    /// Exact JSON path of the offending string; `$` when the payload root itself was a string.
    pub fn field_path(&self) -> &str {
        match self {
            Self::SecretDetected { field_path, .. }
            | Self::PrivateNetworkLeak { field_path, .. }
            | Self::ImplementationCodeBlock { field_path, .. } => field_path,
        }
    }

    /// Stable machine-readable code, namespaced like the DAG validators' `dag.*` codes.
    pub fn code(&self) -> &'static str {
        match self {
            Self::SecretDetected { .. } => "sanitizer.secret_detected",
            Self::PrivateNetworkLeak { .. } => "sanitizer.private_network_leak",
            Self::ImplementationCodeBlock { .. } => "sanitizer.implementation_code_block",
        }
    }

    /// One-sentence description of what was found, safe to log (no secret material).
    pub fn message(&self) -> String {
        match self {
            Self::SecretDetected {
                rule_name,
                redacted_preview,
                ..
            } => format!("outbound payload carries a credential matching L1 rule `{rule_name}` (redacted preview: {redacted_preview})"),
            Self::PrivateNetworkLeak {
                matched_host_or_ip,
                ..
            } => format!("outbound payload leaks a private network fingerprint: {matched_host_or_ip}"),
            Self::ImplementationCodeBlock {
                line_count,
                snippet_head,
                ..
            } => format!(
                "outbound payload carries a {line_count}-line control-flow implementation block starting `{snippet_head}`"
            ),
        }
    }

    /// What the agent must change so the next submission passes.
    pub fn remediation_hint(&self) -> &'static str {
        match self {
            Self::SecretDetected { .. } => {
                "remove the credential; describe what it grants instead of pasting its value"
            }
            Self::PrivateNetworkLeak { .. } => {
                "replace the private IP or internal hostname with a public placeholder"
            }
            Self::ImplementationCodeBlock { .. } => {
                "replace the implementation body with only public contract signatures"
            }
        }
    }

    /// Projects the violation onto the `panel_protocol` `422` body used by `local_ipc`.
    pub fn to_violation_entry(&self) -> ViolationEntry {
        ViolationEntry::new(
            ViolationSource::Sanitizer,
            self.field_path(),
            self.code(),
            self.message(),
            self.remediation_hint(),
        )
    }
}

/// Why [`Sanitizer::scrub_and_validate`] refused a payload.
#[derive(Debug, thiserror::Error)]
pub enum SanitizerError {
    /// The payload could not be round-tripped through `serde_json`.
    #[error("payload is not JSON round-trippable: {0}")]
    Serde(#[from] serde_json::Error),
    /// The payload carried at least one blocking violation; the payload was still rewritten.
    #[error("sanitizer rejected the payload with {} violation(s)", .0.len())]
    Violations(Vec<SanitizerViolation>),
}

impl SanitizerError {
    /// The violations behind [`SanitizerError::Violations`]; empty for serde failures.
    pub fn violations(&self) -> &[SanitizerViolation] {
        match self {
            Self::Serde(_) => &[],
            Self::Violations(violations) => violations,
        }
    }
}

/// The three-layer deterministic outbound gateway.
#[derive(Debug, Clone)]
pub struct Sanitizer {
    config: SanitizerConfig,
}

impl Sanitizer {
    /// Builds a sanitizer bound to one project.
    pub fn new(config: SanitizerConfig) -> Self {
        Self { config }
    }

    /// The settings this sanitizer enforces.
    pub fn config(&self) -> &SanitizerConfig {
        &self.config
    }

    /// Rewrites `<REPO_ROOT>`/`<HOME>` in place across every nested string field of `payload`,
    /// then reports every L1/L2/L3 violation that remains.
    ///
    /// The payload is always rewritten before this returns, so a caller may inspect the scrubbed
    /// payload even when violations are reported (an agent gets one chance to fix them).
    pub fn scrub_and_validate<T: Serialize + DeserializeOwned>(
        &self,
        payload: &mut T,
    ) -> Result<(), SanitizerError> {
        let mut value = serde_json::to_value(&*payload)?;
        let violations = self.scrub_value(&mut value);
        *payload = serde_json::from_value(value)?;
        if violations.is_empty() {
            Ok(())
        } else {
            Err(SanitizerError::Violations(violations))
        }
    }

    /// Rewrites and validates a raw JSON tree, returning every blocking violation in traversal
    /// order. Useful for payloads that are already `serde_json::Value`.
    pub fn scrub_value(&self, value: &mut serde_json::Value) -> Vec<SanitizerViolation> {
        let mut violations = Vec::new();
        self.scrub_node(value, "", &mut violations);
        violations
    }

    /// Normalizes one string: `repo_root` → `<REPO_ROOT>`, then `home_dir` → `<HOME>`.
    pub fn scrub_str(&self, text: &str) -> String {
        let after_repo = replace_path(text, &self.config.repo_root, REPO_ROOT_PLACEHOLDER);
        replace_path(&after_repo, &self.config.home_dir, HOME_PLACEHOLDER)
    }

    fn scrub_node(
        &self,
        node: &mut serde_json::Value,
        path: &str,
        violations: &mut Vec<SanitizerViolation>,
    ) {
        match node {
            serde_json::Value::String(text) => {
                let field_path = if path.is_empty() { "$" } else { path };
                *text = self.scrub_str(text);
                self.inspect_string(text, field_path, violations);
            }
            serde_json::Value::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    let child = format!("{path}[{index}]");
                    self.scrub_node(item, &child, violations);
                }
            }
            serde_json::Value::Object(fields) => {
                for (key, value) in fields.iter_mut() {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    self.scrub_node(value, &child, violations);
                }
            }
            _ => {}
        }
    }

    fn inspect_string(
        &self,
        text: &str,
        field_path: &str,
        violations: &mut Vec<SanitizerViolation>,
    ) {
        let mut named_rule_matched = false;
        for rule in l1_rules() {
            if let Some(found) = (rule.matches)(text) {
                named_rule_matched = true;
                violations.push(SanitizerViolation::SecretDetected {
                    field_path: field_path.to_string(),
                    rule_name: rule.name.to_string(),
                    redacted_preview: redact(&found),
                });
            }
        }
        if !named_rule_matched {
            if let Some(found) = high_entropy_token(text) {
                violations.push(SanitizerViolation::SecretDetected {
                    field_path: field_path.to_string(),
                    rule_name: "high_entropy_token".to_string(),
                    redacted_preview: redact(&found),
                });
            }
        }

        for leak in private_network_leaks(text) {
            violations.push(SanitizerViolation::PrivateNetworkLeak {
                field_path: field_path.to_string(),
                matched_host_or_ip: leak,
            });
        }

        for block in implementation_blocks(text, self.config.max_impl_lines) {
            violations.push(SanitizerViolation::ImplementationCodeBlock {
                field_path: field_path.to_string(),
                line_count: block.line_count,
                snippet_head: block.snippet_head,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Rule engine
// ---------------------------------------------------------------------------

/// AWS access key id: `AKIA…`/`ASIA…` followed by 16 upper-case alphanumerics.
static AWS_ACCESS_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").expect("valid AWS regex"));

/// OpenAI/Anthropic secret keys: `sk-…` and `sk-ant-…`.
static OPENAI_ANTHROPIC_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").expect("valid sk- regex"));

/// GitHub tokens: `ghp_…`, `gho_…`, `ghs_…`, `ghu_…`, `ghr_…`, and fine-grained `github_pat_…`.
static GITHUB_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})")
        .expect("valid GitHub token regex")
});

/// PEM private-key armour, including `BEGIN RSA PRIVATE KEY` and `BEGIN OPENSSH PRIVATE KEY`.
static PEM_PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----").expect("valid PEM regex")
});

/// Credentials embedded in a URL authority: `scheme://user:password@host`.
static URL_BASIC_AUTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"://[^/\s:@]+:[^/\s@]+@").expect("valid basic-auth regex"));

/// `.env`-style assignment; the name must look secret-bearing and the value literal-like.
static ENV_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z_][A-Za-z0-9_.]*)\s*=\s*(\S+)").expect("valid env-assignment regex")
});

/// Key-name fragments that mark a `.env` assignment as secret-bearing.
const SECRET_KEY_FRAGMENTS: &[&str] = &[
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PWD",
    "PRIVATE",
    "ACCESS_KEY",
    "APIKEY",
    "API_KEY",
    "CREDENTIAL",
    "SALT",
];

/// Values that are obviously not secrets, so a `.env` match is not reported.
const NON_SECRET_VALUES: &[&str] = &[
    "true",
    "false",
    "null",
    "none",
    "nil",
    "undefined",
    "changeme",
    "placeholder",
    "todo",
];

/// IPv4 dotted quad candidate.
static IPV4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}\b").expect("valid IP regex")
});

/// Host-like token: labels joined by dots, plus dashes and underscores.
static HOST_LIKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9][A-Za-z0-9._-]*").expect("valid host regex"));

/// Corporate internal top-level labels blocked by L2.
const INTERNAL_SUFFIXES: &[&str] = &["internal", "corp", "local"];

/// Keywords that make a line inside a brace body an implementation statement.
const CONTROL_FLOW_KEYWORDS: &[&str] =
    &["if", "else", "while", "loop", "match", "switch", "return"];

/// First token of a type/contract declaration, after attributes and modifiers.
static CONTRACT_DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:#\[[^\]]*\]\s*)*(?:(?:pub(?:\([^)]*\))?|export|default|declare|abstract|async|unsafe|readonly|extern(?:\s+"[^"]*")?)\s+)*(?:trait|struct|enum|union|interface|type|fn|impl|mod|use|namespace|class|record|where)\b"#,
    )
    .expect("valid declaration regex")
});

/// Lower-case hexadecimal content hashes (git `HEAD` SHAs, checksums): high entropy, not secrets.
static HEX_LOWER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{7,64}$").expect("valid hex regex"));

struct SecretRule {
    name: &'static str,
    matches: fn(&str) -> Option<String>,
}

fn l1_rules() -> Vec<SecretRule> {
    vec![
        SecretRule {
            name: "aws_access_key",
            matches: |text| first_match(&AWS_ACCESS_KEY, text),
        },
        SecretRule {
            name: "openai_or_anthropic_key",
            matches: |text| first_match(&OPENAI_ANTHROPIC_KEY, text),
        },
        SecretRule {
            name: "github_token",
            matches: |text| first_match(&GITHUB_TOKEN, text),
        },
        SecretRule {
            name: "pem_private_key",
            matches: |text| first_match(&PEM_PRIVATE_KEY, text),
        },
        SecretRule {
            name: "url_basic_auth",
            matches: |text| first_match(&URL_BASIC_AUTH, text),
        },
        SecretRule {
            name: "dotenv_secret",
            matches: dotenv_secret,
        },
    ]
}

fn first_match(pattern: &Regex, text: &str) -> Option<String> {
    pattern.find(text).map(|found| found.as_str().to_string())
}

fn dotenv_secret(text: &str) -> Option<String> {
    for captures in ENV_ASSIGNMENT.captures_iter(text) {
        let (Some(name), Some(value)) = (captures.get(1), captures.get(2)) else {
            continue;
        };
        let name = name.as_str().to_ascii_uppercase();
        if !SECRET_KEY_FRAGMENTS
            .iter()
            .any(|fragment| name.contains(fragment))
        {
            continue;
        }
        if !looks_like_secret_value(value.as_str()) {
            continue;
        }
        return Some(
            captures
                .get(0)
                .expect("whole assignment")
                .as_str()
                .to_string(),
        );
    }
    None
}

fn looks_like_secret_value(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    if NON_SECRET_VALUES.contains(&lowered.as_str()) {
        return false;
    }
    if value.chars().count() < 8 || value.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    value.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.' | ':' | '@')
    })
}

/// Character class of an opaque credential: no path or URL separators, so hostnames and file
/// paths never masquerade as tokens.
static TOKEN_CANDIDATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9_+=-][A-Za-z0-9_+=.-]*").expect("valid token-candidate regex")
});

/// Canonical UUID shape (`550e8400-e29b-41d4-a716-446655440000`): an identifier, not a secret.
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
        .expect("valid UUID regex")
});

/// Long, dense, non-hex tokens are treated as opaque credentials.
fn high_entropy_token(text: &str) -> Option<String> {
    for candidate in TOKEN_CANDIDATE.find_iter(text) {
        let token = candidate.as_str();
        if !looks_like_opaque_token(token) {
            continue;
        }
        if shannon_entropy(token) >= 3.6 {
            return Some(token.to_string());
        }
    }
    None
}

fn looks_like_opaque_token(token: &str) -> bool {
    let length = token.chars().count();
    if !(20..=256).contains(&length) {
        return false;
    }
    let is_opaque_char =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.');
    if !token.chars().all(is_opaque_char) {
        return false;
    }
    if HEX_LOWER.is_match(token) || UUID.is_match(token) {
        // A git SHA, checksum, or UUID: high entropy, but public by design.
        return false;
    }
    let has_digit = token.chars().any(|c| c.is_ascii_digit());
    let has_alpha = token.chars().any(|c| c.is_ascii_alphabetic());
    has_digit && has_alpha
}

fn shannon_entropy(text: &str) -> f64 {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0usize; 256];
    for byte in bytes {
        counts[*byte as usize] += 1;
    }
    let length = bytes.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let probability = *count as f64 / length;
            -probability * probability.log2()
        })
        .sum()
}

fn private_network_leaks(text: &str) -> Vec<String> {
    let mut leaks: Vec<String> = Vec::new();
    let mut push = |leak: String| {
        if !leaks.contains(&leak) {
            leaks.push(leak);
        }
    };

    for found in IPV4.find_iter(text) {
        if is_rfc1918(found.as_str()) {
            push(found.as_str().to_string());
        }
    }
    for found in HOST_LIKE.find_iter(text) {
        let host = found.as_str();
        if is_internal_domain(host) {
            push(host.to_string());
        }
    }
    leaks
}

fn is_rfc1918(candidate: &str) -> bool {
    let octets: Vec<u8> = candidate
        .split('.')
        .filter_map(|octet| octet.parse::<u8>().ok())
        .collect();
    if octets.len() != 4 {
        return false;
    }
    let [first, second, _, _] = [octets[0], octets[1], octets[2], octets[3]];
    match first {
        10 => true,
        172 => (16..=31).contains(&second),
        192 => second == 168,
        // 127.0.0.0/8 loopback and every public range stay allowed.
        _ => false,
    }
}

fn is_internal_domain(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').filter(|label| !label.is_empty()).collect();
    if labels.len() < 2 {
        return false;
    }
    let suffix = labels[labels.len() - 1].to_ascii_lowercase();
    INTERNAL_SUFFIXES.contains(&suffix.as_str())
        && labels.iter().all(|label| {
            label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
}

struct ImplementationBlock {
    line_count: usize,
    snippet_head: String,
}

/// Every contiguous implementation run in `text`, each longer than `max_impl_lines` and containing
/// at least one execution marker.
///
/// A body that arrives as an escaped JSON string (`"fn x() {\n let mut … \n}"`) is *not* a single
/// line: the literal `\n` sequences are line breaks in the payload the model produced, so they are
/// normalized before the scan. Without that, a >15-line straight-line body pasted into a single JSON
/// string would score as one line and pass the redline.
fn implementation_blocks(text: &str, max_impl_lines: usize) -> Vec<ImplementationBlock> {
    let normalized;
    let text = if !text.contains('\n') && text.contains("\\n") {
        normalized = text.replace("\\r\\n", "\n").replace("\\n", "\n");
        normalized.as_str()
    } else {
        text
    };
    if !text.contains('\n') {
        return Vec::new();
    }

    let mut blocks = Vec::new();
    let mut depth: i32 = 0;
    let mut run: Vec<String> = Vec::new();
    let mut run_has_control_flow = false;

    for raw in text.lines() {
        let line = raw.trim();
        if is_code_fence(line) {
            continue;
        }
        if depth == 0 {
            flush_block(
                &mut run,
                &mut run_has_control_flow,
                max_impl_lines,
                &mut blocks,
            );
        }

        let analysed = strip_comment_and_string_literals(raw);
        let trimmed = analysed.trim();
        if depth >= 1
            && !trimmed.is_empty()
            && trimmed.chars().any(|c| c.is_ascii_alphanumeric())
            && !is_comment_line(line)
            && !CONTRACT_DECL.is_match(trimmed)
        {
            run.push(line.to_string());
            if has_control_flow(trimmed) {
                run_has_control_flow = true;
            }
        }

        depth = (depth + brace_delta(trimmed)).max(0);
    }

    flush_block(
        &mut run,
        &mut run_has_control_flow,
        max_impl_lines,
        &mut blocks,
    );
    blocks
}

fn flush_block(
    run: &mut Vec<String>,
    run_has_control_flow: &mut bool,
    max_impl_lines: usize,
    blocks: &mut Vec<ImplementationBlock>,
) {
    if run.len() > max_impl_lines && *run_has_control_flow {
        blocks.push(ImplementationBlock {
            line_count: run.len(),
            snippet_head: truncate_head(&run[0]),
        });
    }
    run.clear();
    *run_has_control_flow = false;
}

/// True when `line` is an implementation statement rather than contract syntax.
///
/// The marker set is the one `docs/specs/m4-panel-worker.md` §"L3 Control-Flow Implementation Block
/// Classifier" names: the control-flow keywords, `.await`, a `?` propagation operator, and the
/// statement forms `let mut ` / `const `. Three of those are narrowed so contract syntax stays
/// exempt:
///
/// * `for<'a> Fn(&'a str)` is a higher-ranked trait bound, not a loop, so `for` followed by `<` does
///   not count;
/// * `name?: string` is a TypeScript optional member, so `?` followed by `:` does not count;
/// * a `const` declaration at type level (`const MAX: u32 = 15;`) is skipped by
///   [`CONTRACT_DECL`], and the marker only fires on `const` inside a brace body.
fn has_control_flow(line: &str) -> bool {
    if line.contains(".await") || contains_propagation_operator(line) {
        return true;
    }
    if line.contains("let mut ") || line.contains("const ") {
        return true;
    }
    if CONTROL_FLOW_KEYWORDS
        .iter()
        .any(|keyword| find_standalone(line, keyword).is_some())
    {
        return true;
    }
    match find_standalone(line, "for") {
        Some(at) => !line[at + "for".len()..].trim_start().starts_with('<'),
        None => false,
    }
}

/// Whether `line` applies a `?` operator (`foo()?`, `value?;`) rather than declaring an optional
/// member (`name?: string`), a ternary (`a ? b : c`), or a Rust lifetime bound (`&'a T`).
fn contains_propagation_operator(line: &str) -> bool {
    let bytes = line.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte != b'?' {
            continue;
        }
        let after = line[at + 1..].trim_start();
        let before = line[..at].trim_end();
        let applied_to_value = before.chars().next_back().is_some_and(|previous| {
            previous.is_alphanumeric() || matches!(previous, '_' | ')' | ']')
        });
        let statement_continues = after.is_empty()
            || after.starts_with(';')
            || after.starts_with(',')
            || after.starts_with(')')
            || after.starts_with('}');
        if applied_to_value && statement_continues {
            return true;
        }
    }
    false
}

/// Finds `keyword` as a whole word, returning its byte offset.
fn find_standalone(line: &str, keyword: &str) -> Option<usize> {
    let mut search_from = 0;
    while let Some(offset) = line[search_from..].find(keyword) {
        let at = search_from + offset;
        let before = line[..at].chars().next_back();
        let after = line[at + keyword.len()..].chars().next();
        let is_word = |adjacent: Option<char>| adjacent.is_some_and(is_identifier_char);
        if !is_word(before) && !is_word(after) {
            return Some(at);
        }
        search_from = at + keyword.len();
    }
    None
}

fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn truncate_head(line: &str) -> String {
    const MAX: usize = 120;
    if line.chars().count() <= MAX {
        return line.to_string();
    }
    line.chars().take(MAX).collect()
}

fn is_code_fence(line: &str) -> bool {
    line.starts_with("```") || line.starts_with("~~~")
}

fn is_comment_line(line: &str) -> bool {
    line.starts_with("//")
        || line.starts_with("/*")
        || line.starts_with('*')
        || line.starts_with("#")
        || line.starts_with("<!--")
}

/// Drops a trailing `//` comment and any double-quoted literal so brace counting and marker
/// detection never see prose or string contents.
fn strip_comment_and_string_literals(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            if c == '\\' {
                chars.next();
            } else if c == '"' {
                in_string = false;
                out.push(' ');
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            break;
        }
        if c == '"' {
            in_string = true;
            out.push(' ');
            continue;
        }
        out.push(c);
    }
    out
}

fn brace_delta(line: &str) -> i32 {
    let opens = line.chars().filter(|c| *c == '{').count() as i32;
    let closes = line.chars().filter(|c| *c == '}').count() as i32;
    opens - closes
}

fn redact(found: &str) -> String {
    let length = found.chars().count();
    let prefix: String = found.chars().take(4).collect();
    format!("{prefix}…({length} chars)")
}

/// Replaces `root` with `placeholder` wherever it appears on a path boundary.
fn replace_path(text: &str, root: &std::path::Path, placeholder: &str) -> String {
    let needle = root.to_string_lossy();
    let needle = needle.trim_end_matches(['/', '\\']);
    if needle.is_empty() || needle == "/" {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find(needle) {
        let start = cursor + offset;
        let end = start + needle.len();
        out.push_str(&text[cursor..start]);
        if is_boundary(text[..start].chars().next_back()) && is_boundary(text[end..].chars().next())
        {
            out.push_str(placeholder);
        } else {
            out.push_str(&text[start..end]);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn is_boundary(adjacent: Option<char>) -> bool {
    match adjacent {
        None => true,
        Some(c) => !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.')),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    const REPO_ROOT: &str = "/home/alice/work/panel";
    const HOME: &str = "/home/alice";

    fn sanitizer() -> Sanitizer {
        Sanitizer::new(SanitizerConfig::new(REPO_ROOT, HOME))
    }

    fn violations_of<T: Serialize + DeserializeOwned>(payload: &mut T) -> Vec<SanitizerViolation> {
        match sanitizer().scrub_and_validate(payload) {
            Ok(()) => Vec::new(),
            Err(error) => error.violations().to_vec(),
        }
    }

    fn single_violation<T: Serialize + DeserializeOwned>(payload: &mut T) -> SanitizerViolation {
        let violations = violations_of(payload);
        assert_eq!(
            violations.len(),
            1,
            "expected exactly one violation: {violations:?}"
        );
        violations.into_iter().next().unwrap()
    }

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Nested {
        label: String,
        paths: Vec<String>,
        inner: Option<Leaf>,
        lookup: BTreeMap<String, String>,
        revision: u32,
    }

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Leaf {
        source: String,
    }

    #[test]
    fn paths_are_rewritten_in_place_across_every_nested_string() {
        let mut payload = Nested {
            label: format!("scanned {REPO_ROOT}/crates/panel-worker/src/lib.rs"),
            paths: vec![
                REPO_ROOT.to_string(),
                format!("{HOME}/.config/panel/ipc.token"),
                "/opt/vendor/third_party/lib.rs".to_string(),
            ],
            inner: Some(Leaf {
                source: format!("{HOME}/work/panel/README.md"),
            }),
            lookup: BTreeMap::from([("abs".to_string(), format!("{REPO_ROOT}/docs"))]),
            revision: 7,
        };

        sanitizer()
            .scrub_and_validate(&mut payload)
            .expect("locally-rooted paths are not violations");

        assert_eq!(
            payload.label,
            "scanned <REPO_ROOT>/crates/panel-worker/src/lib.rs"
        );
        assert_eq!(
            payload.paths,
            vec![
                "<REPO_ROOT>".to_string(),
                "<HOME>/.config/panel/ipc.token".to_string(),
                "/opt/vendor/third_party/lib.rs".to_string(),
            ]
        );
        assert_eq!(
            payload.inner.as_ref().map(|leaf| leaf.source.as_str()),
            Some("<REPO_ROOT>/README.md")
        );
        assert_eq!(payload.lookup["abs"], "<REPO_ROOT>/docs");
        assert_eq!(payload.revision, 7);
    }

    #[test]
    fn repo_root_wins_over_home_dir_when_the_repo_lives_under_home() {
        assert_eq!(
            sanitizer().scrub_str("/home/alice/work/panel/crates/x"),
            "<REPO_ROOT>/crates/x"
        );
        assert_eq!(
            sanitizer().scrub_str("/home/alice/.ssh/id_ed25519"),
            "<HOME>/.ssh/id_ed25519"
        );
    }

    #[test]
    fn scrub_str_requires_a_path_boundary_around_the_match() {
        let sanitizer = Sanitizer::new(SanitizerConfig::new("/srv/panel", HOME));
        assert_eq!(sanitizer.scrub_str("/srv/panelista/x"), "/srv/panelista/x");
        assert_eq!(sanitizer.scrub_str("/srv/panel"), "<REPO_ROOT>");
        assert_eq!(
            sanitizer.scrub_str("see /srv/panel/x:12"),
            "see <REPO_ROOT>/x:12"
        );
        assert_eq!(
            sanitizer.scrub_str("/home/alice/.ssh/id_ed25519"),
            "<HOME>/.ssh/id_ed25519"
        );
        assert_eq!(
            sanitizer.scrub_str("/opt/vendor/lib.rs"),
            "/opt/vendor/lib.rs"
        );
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct Envelope {
        stage: String,
        comparison_report: Report,
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct Report {
        rejected_from_mcp: Vec<Rejection>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct Rejection {
        code_reference: String,
        evidence_summary: String,
    }

    fn envelope_with(evidence_summary: &str) -> Envelope {
        Envelope {
            stage: "specify".to_string(),
            comparison_report: Report {
                rejected_from_mcp: vec![Rejection {
                    code_reference: "<REPO_ROOT>/src/auth/mod.rs:42".to_string(),
                    evidence_summary: evidence_summary.to_string(),
                }],
            },
        }
    }

    const EVIDENCE_PATH: &str = "comparison_report.rejected_from_mcp[0].evidence_summary";

    #[test]
    fn l1_detects_aws_access_key_at_the_exact_json_field_path() {
        let mut payload = envelope_with("leaked AKIAIOSFODNN7EXAMPLE in the deploy script");
        let violation = single_violation(&mut payload);

        match &violation {
            SanitizerViolation::SecretDetected {
                field_path,
                rule_name,
                redacted_preview,
            } => {
                assert_eq!(field_path, EVIDENCE_PATH);
                assert_eq!(rule_name, "aws_access_key");
                assert!(!redacted_preview.contains("IOSFODNN7EXAMPLE"));
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }
        assert_eq!(violation.code(), "sanitizer.secret_detected");
    }

    #[test]
    fn l1_detects_openai_and_anthropic_sk_keys() {
        for secret in [
            "OPENAI_API_KEY holds sk-proj-Qk3vB9mZx2Lp7RtW1YcHn6Dd",
            "key sk-ant-api03-Qk3vB9mZx2Lp7RtW1YcHn6Dd",
        ] {
            let mut payload = envelope_with(secret);
            let violation = single_violation(&mut payload);
            match violation {
                SanitizerViolation::SecretDetected { rule_name, .. } => {
                    assert_eq!(rule_name, "openai_or_anthropic_key", "for {secret}")
                }
                other => panic!("expected SecretDetected for {secret}, got {other:?}"),
            }
        }
    }

    #[test]
    fn l1_detects_github_personal_access_tokens() {
        for secret in [
            "ghp_0123456789abcdefghijABCDEFGHIJ012345",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOP",
        ] {
            let mut payload = envelope_with(secret);
            let violation = single_violation(&mut payload);
            match violation {
                SanitizerViolation::SecretDetected { rule_name, .. } => {
                    assert_eq!(rule_name, "github_token", "for {secret}")
                }
                other => panic!("expected SecretDetected for {secret}, got {other:?}"),
            }
        }
    }

    #[test]
    fn l1_detects_pem_private_key_blocks() {
        let mut payload = envelope_with(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
        );
        match single_violation(&mut payload) {
            SanitizerViolation::SecretDetected { rule_name, .. } => {
                assert_eq!(rule_name, "pem_private_key")
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }
    }

    #[test]
    fn l1_detects_url_basic_auth_credentials() {
        let mut payload =
            envelope_with("clone https://deploy:hunter2@git.internal.example/repo.git");
        match single_violation(&mut payload) {
            SanitizerViolation::SecretDetected { rule_name, .. } => {
                assert_eq!(rule_name, "url_basic_auth")
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }
    }

    #[test]
    fn l1_detects_dotenv_secret_assignments() {
        let mut payload = envelope_with("DATABASE_PASSWORD=hunter2-super-secret\nDEBUG=true");
        match single_violation(&mut payload) {
            SanitizerViolation::SecretDetected {
                rule_name,
                redacted_preview,
                ..
            } => {
                assert_eq!(rule_name, "dotenv_secret");
                assert!(!redacted_preview.contains("hunter2"));
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }
    }

    #[test]
    fn l1_detects_high_shannon_entropy_tokens() {
        let mut payload = envelope_with("session 9f8Kq2LmPzXv7Rt4Bw1Yc6Hn3Jd0Ga5S expired");
        match single_violation(&mut payload) {
            SanitizerViolation::SecretDetected { rule_name, .. } => {
                assert_eq!(rule_name, "high_entropy_token")
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }
    }

    #[test]
    fn l1_lets_git_shas_placeholders_paths_and_prose_through() {
        let mut payload = envelope_with(
            "HEAD is c41031e0a1b2c3d4e5f60718293a4b5c6d7e8f90 under <REPO_ROOT>/src/lib.rs; \
             the user asked if we should refactor the scanner while keeping the public API stable",
        );
        assert!(violations_of(&mut payload).is_empty());
    }

    #[test]
    fn l2_detects_rfc1918_ipv4_and_allows_loopback_and_public_addresses() {
        for leaked in ["10.10.2.5", "172.16.0.9", "172.31.255.1", "192.168.1.20"] {
            let mut payload = envelope_with(&format!("service reachable at {leaked}:8080"));
            match single_violation(&mut payload) {
                SanitizerViolation::PrivateNetworkLeak {
                    field_path,
                    matched_host_or_ip,
                } => {
                    assert_eq!(field_path, EVIDENCE_PATH);
                    assert_eq!(matched_host_or_ip, leaked);
                }
                other => panic!("expected PrivateNetworkLeak for {leaked}, got {other:?}"),
            }
        }

        for allowed in ["127.0.0.1", "172.32.0.1", "8.8.8.8"] {
            let mut payload = envelope_with(&format!("listen on {allowed}"));
            assert!(
                violations_of(&mut payload).is_empty(),
                "{allowed} must not be treated as RFC1918"
            );
        }
    }

    #[test]
    fn l2_detects_corporate_internal_domains() {
        for host in ["registry.corp.internal", "build.corp", "printer.local"] {
            let mut payload = envelope_with(&format!("mirror at {host}/v2"));
            match single_violation(&mut payload) {
                SanitizerViolation::PrivateNetworkLeak {
                    matched_host_or_ip, ..
                } => assert_eq!(matched_host_or_ip, host),
                other => panic!("expected PrivateNetworkLeak for {host}, got {other:?}"),
            }
        }
    }

    const PUBLIC_CONTRACT_BLOCK: &str = r#"
```rust
/// Read-only snapshot of a bound repository.
pub trait RepoFactsSource {
    fn head_commit_sha(&self) -> &str;
    fn tech_stack(&self) -> &[String];
    fn module_topology(&self) -> &[ModuleTopologyEntry];
    fn build_and_test_cmds(&self) -> &[String];
    fn scanned_at_ms(&self) -> i64;
}

pub struct RepoBaselineFacts {
    pub project_id: String,
    pub head_commit_sha: String,
    pub tech_stack: Vec<String>,
    pub module_topology: Vec<ModuleTopologyEntry>,
    pub build_and_test_cmds: Vec<String>,
    pub scanned_at_ms: i64,
}

pub struct ModuleTopologyEntry {
    pub path: String,
    pub summary: String,
    pub depends_on: Vec<String>,
}

pub enum ContractItemKind {
    Struct,
    Enum,
    Trait,
    Interface,
    TypeAlias,
}

pub type ContractIndex = std::collections::BTreeMap<String, Vec<ContractItemKind>>;

pub fn load_contracts(store: &ContractStore) -> Result<ContractIndex, ContractError>;

pub fn diff_contracts(before: &ContractIndex, after: &ContractIndex) -> ContractDiffSummary;

pub fn ensure_owned_paths_allowed(ticket: &TicketSpec, paths: &[String]) -> Result<(), BoundaryError>;

pub struct TicketSpec {
    pub ticket_id: String,
    pub owned_paths: Vec<String>,
    pub shared_readonly_paths: Vec<String>,
    pub verify_cmds: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub depends_on: Vec<String>,
}

pub struct ContractDiffSummary {
    pub added: ContractIndex,
    pub removed: ContractIndex,
    pub changed: ContractIndex,
    pub truncated: bool,
}

pub enum BoundaryError {
    OutOfBounds { path: String },
    EmptyOwnedPaths { ticket_id: String },
}

pub fn summarize_acceptance(bundle: &AcceptanceBundle) -> Result<ContractDiffSummary, BoundaryError>;
```
"#;

    const PUBLIC_CONTRACT_BLOCK_TS: &str = r#"
```typescript
export interface ModuleTopologyEntry {
  path: string;
  summary: string;
  depends_on: string[];
}

export interface RepoBaselineFacts {
  project_id: string;
  head_commit_sha: string;
  tech_stack: string[];
  module_topology: ModuleTopologyEntry[];
  build_and_test_cmds: string[];
  scanned_at_ms: number;
}

export type ContractKind = 'struct' | 'enum' | 'trait' | 'interface' | 'type_alias';

export type ContractIndex = Record<string, ContractKind[]>;

export declare function loadContracts(store: ContractStore): Promise<ContractIndex>;

export declare function diffContracts(before: ContractIndex, after: ContractIndex): ContractDiffSummary;

export interface ContractDiffSummary {
  added: ContractIndex;
  removed: ContractIndex;
  changed: ContractIndex;
  truncated: boolean;
}

export interface TicketSpec {
  ticket_id: string;
  owned_paths: string[];
  shared_readonly_paths: string[];
  verify_cmds: string[];
  acceptance_criteria: string[];
  depends_on: string[];
}

export interface VerifyReport {
  ticket_id: string;
  phase: 'phase_a' | 'phase_b';
  commands: string[];
  succeeded: boolean;
  log_tail: string;
}

export interface FileDiffSummary {
  path: string;
  added: number;
  removed: number;
}

export interface AcceptanceBundle {
  brief_id: string;
  ticket_reports: VerifyReport[];
  file_diffs: FileDiffSummary[];
  contract_diff: ContractDiffSummary;
}

```
"#;

    #[test]
    fn l3_passes_arbitrarily_long_public_contract_signatures() {
        for block in [PUBLIC_CONTRACT_BLOCK, PUBLIC_CONTRACT_BLOCK_TS] {
            assert!(
                block.lines().count() > 40,
                "the fixture must exceed the L3 line threshold"
            );
            let mut payload = envelope_with(block);
            assert!(
                violations_of(&mut payload).is_empty(),
                "public contract signatures must pass L3: {:?}",
                violations_of(&mut payload)
            );
        }
    }

    const IMPLEMENTATION_BLOCK: &str = r#"
```rust
pub async fn settle(orders: &[Order], queue: &mut Queue, cap: u64) -> Result<Summary, Error> {
    let mut total = queue.pending_total();
    let mut applied = 0;
    for order in orders {
        if order.cancelled {
            queue.release(order.id());
            total = total.saturating_sub(order.qty);
            applied += 1;
            log::debug!("skipped cancelled order {}", order.id());
            continue;
        }
        match order.kind {
            Kind::Market => total += order.qty,
            Kind::Limit => total += order.qty.max(1),
            Kind::Stop => total += order.qty.min(cap),
        }
        applied += 1;
        log::debug!("applied order {}", order.id());
        total = total.min(cap);
        if total > cap {
            return Err(Error::OverCap);
        }
        queue.commit(order.id()).await?;
        log::debug!("committed order {}", order.id());
        applied += 1;
        total = total.saturating_add(applied);
        while total > cap {
            total -= 1;
        }
        log::debug!("rebalanced to {}", total);
    }
    Ok(Summary { total, applied })
}
```
"#;

    #[test]
    fn l3_rejects_a_long_control_flow_implementation_block() {
        let mut payload = envelope_with(IMPLEMENTATION_BLOCK);
        let violation = single_violation(&mut payload);
        match violation {
            SanitizerViolation::ImplementationCodeBlock {
                field_path,
                line_count,
                snippet_head,
            } => {
                assert_eq!(field_path, EVIDENCE_PATH);
                assert!(
                    line_count > DEFAULT_MAX_IMPL_LINES,
                    "line_count was {line_count}"
                );
                assert!(
                    snippet_head.contains("let mut total"),
                    "snippet_head was {snippet_head}"
                );
            }
            other => panic!("expected ImplementationCodeBlock, got {other:?}"),
        }
    }

    /// The m4 spec's marker list includes `?`, `let mut ` and `const `: a >15-line straight-line
    /// body that only propagates errors and rebinds local state is still business implementation.
    #[test]
    fn l3_counts_the_spec_markers_even_without_control_flow() {
        let mut lines =
            vec!["pub fn settle(queue: &mut Queue) -> Result<u64, Error> {".to_string()];
        for index in 0..18 {
            lines.push(format!("    let mut slot{index} = queue.take()?;"));
        }
        lines.push("    Ok(1)".to_string());
        lines.push("}".to_string());
        let body = format!("```rust\n{}\n```", lines.join("\n"));

        let mut payload = envelope_with(&body);
        let violation = single_violation(&mut payload);
        assert!(
            matches!(
                violation,
                SanitizerViolation::ImplementationCodeBlock { ref snippet_head, line_count, .. }
                    if snippet_head.contains("let mut slot0") && line_count > DEFAULT_MAX_IMPL_LINES
            ),
            "expected an implementation-block violation, got {violation:?}"
        );

        // The same body without any statement marker is a long list of calls, not an implementation
        // block, so a generator-style payload is not a false positive.
        let plain = (0..20)
            .map(|index| format!("    queue.accept(Item::new({index}));"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut allowed = envelope_with(&format!(
            "```rust\npub fn seed(queue: &mut Queue) {{\n{plain}\n}}\n```"
        ));
        assert!(violations_of(&mut allowed).is_empty());
    }

    /// Contract syntax keeps its exemption: a TypeScript optional member is not a `?` propagation,
    /// and a `for<'a>` bound is not a loop.
    #[test]
    fn l3_does_not_count_optional_members_or_higher_ranked_bounds() {
        let mut lines = vec!["interface Order {".to_string()];
        for index in 0..20 {
            lines.push(format!("  field{index}?: string;"));
        }
        lines.push("}".to_string());
        lines.push("type Mapper = fn(for<'a> &'a str) -> usize;".to_string());
        let body = format!("```typescript\n{}\n```", lines.join("\n"));

        let mut payload = envelope_with(&body);
        assert!(
            violations_of(&mut payload).is_empty(),
            "a contract with optional members and an HRTB stays contract syntax: {:?}",
            violations_of(&mut payload)
        );
    }

    /// A body that reaches the gate as a single JSON string with escaped newlines is still a >15-line
    /// implementation block, not one line.
    #[test]
    fn l3_counts_a_body_whose_newlines_are_escaped() {
        let mut lines = vec!["fn settle() -> Result<(), Error> {".to_string()];
        for index in 0..18 {
            lines.push(format!("    let row{index} = load({index})?;"));
        }
        lines.push("    Ok(())".to_string());
        lines.push("}".to_string());
        let escaped = lines.join("\\n");

        let mut payload = envelope_with(&escaped);
        let violation = single_violation(&mut payload);
        assert!(
            matches!(
                violation,
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "an escaped-newline body is scanned line by line, got {violation:?}"
        );
    }

    #[test]
    fn l3_lets_a_short_function_body_through() {
        let mut payload = envelope_with(
            "```rust\nfn add(a: u32, b: u32) -> u32 {\n    if b == 0 {\n        return a;\n    }\n    a + b\n}\n```",
        );
        assert!(violations_of(&mut payload).is_empty());
    }

    #[test]
    fn a_raised_l3_threshold_lets_a_longer_body_through() {
        let permissive =
            Sanitizer::new(SanitizerConfig::new(REPO_ROOT, HOME).with_max_impl_lines(64));
        let mut payload = envelope_with(IMPLEMENTATION_BLOCK);
        permissive
            .scrub_and_validate(&mut payload)
            .expect("a 64-line threshold accepts the 26-line body");
    }

    #[test]
    fn payloads_that_cannot_round_trip_through_json_are_reported_as_serde_errors() {
        let mut payload = f64::NAN;
        let error = sanitizer()
            .scrub_and_validate(&mut payload)
            .expect_err("NaN has no JSON representation");
        assert!(matches!(error, SanitizerError::Serde(_)), "{error:?}");
        assert!(error.violations().is_empty());
    }

    #[test]
    fn violations_map_onto_structured_422_entries() {
        let mut payload = envelope_with("token AKIAIOSFODNN7EXAMPLE");
        let violation = single_violation(&mut payload);
        let entry = violation.to_violation_entry();
        assert_eq!(entry.source, ViolationSource::Sanitizer);
        assert_eq!(entry.field_path, EVIDENCE_PATH);
        assert_eq!(entry.code, "sanitizer.secret_detected");
        assert!(!entry.message.contains("IOSFODNN7EXAMPLE"));
        assert!(!entry.remediation_hint.is_empty());
    }

    #[test]
    fn violations_are_reported_for_a_bare_string_payload() {
        let mut payload = "aws AKIAIOSFODNN7EXAMPLE".to_string();
        let violation = single_violation(&mut payload);
        assert_eq!(violation.field_path(), "$");
    }

    #[test]
    fn every_violation_family_can_be_reported_in_one_pass() {
        let mut payload = envelope_with(
            "key sk-proj-Qk3vB9mZx2Lp7RtW1YcHn6Dd via 10.10.2.5\n\
             ```rust\nfn settle() {\n    if true {\n        return;\n    }\n}\n```",
        );
        let codes: Vec<&str> = violations_of(&mut payload)
            .iter()
            .map(SanitizerViolation::code)
            .collect();
        assert!(codes.contains(&"sanitizer.secret_detected"), "{codes:?}");
        assert!(
            codes.contains(&"sanitizer.private_network_leak"),
            "{codes:?}"
        );
    }
}
