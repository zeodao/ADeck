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
//! * **L1 blocking** — AWS/OpenAI/Anthropic/GitHub credentials, GCP/Slack/GitLab/Stripe/npm tokens,
//!   PEM private keys, URL basic-auth credentials, quoted or unquoted `.env` secret assignments,
//!   Base64 secrets that carry `/` (AWS Secret Access Keys), and high-entropy tokens become
//!   [`SanitizerViolation::SecretDetected`]. Both the values **and the keys** of a JSON object are
//!   inspected: a credential pasted as a key is outbound text like any other.
//! * **L2 blocking** — RFC1918, CGNAT (`100.64.0.0/10`) and link-local (`169.254.0.0/16`, where
//!   cloud metadata lives) IPv4 addresses, IPv6 unique-local (`fc00::/7`) and link-local
//!   (`fe80::/10`) addresses, and corporate internal domains (`*.internal`, `*.corp`, `*.local`)
//!   become [`SanitizerViolation::PrivateNetworkLeak`]. Loopback is exempt: every `local_ipc` URL
//!   on this machine is one.
//! * **L3 blocking** — a run of more than [`SanitizerConfig::max_impl_lines`] contiguous
//!   implementation lines inside a `{ … }` body that contains control flow becomes
//!   [`SanitizerViolation::ImplementationCodeBlock`]; pure public contract signatures
//!   (`trait`/`struct`/`enum`/`interface`/`type`/bodiless `fn`) may be arbitrarily long. A
//!   brace-less language (Python, Ruby, SQL, Bash) is measured by indentation instead.
//!
//! # Known heuristics (deterministic, documented on purpose)
//!
//! * A string that matches a named L1 rule reports that rule and skips the high-entropy sweep, so
//!   one field reports one credential kind instead of stacking near-duplicates.
//! * Lower-case hex content hashes (git SHAs, checksums), canonical UUIDs, and Hub-minted entity
//!   identifiers (`^(project|brief|card|ticket|session|cmd|worker)_[0-9a-f]{8,32}$`) are excluded
//!   from the high-entropy sweep: they are high entropy but public by design, and
//!   `RepoBaselineFacts` carries both a `HEAD` SHA and a `project_<16 hex>` id.
//! * A Base64 blob only counts as a secret when it mixes upper case, lower case, and digits and uses
//!   at least one `/` or `+`; a repository path has no upper case and no digits, so `<REPO_ROOT>/…`
//!   can never match.
//! * `.local` is both an mDNS suffix and a common config-file suffix (`env.local`), so a `.local`
//!   name is only a leak when the text around it shows host usage (a port, a trailing path, a URL
//!   authority, or a third label).
//! * Credential candidates never span path/URL separators, so hostnames and file paths are not
//!   mistaken for opaque tokens.
//! * L3 counts implementation lines inside a brace body and requires at least one control-flow
//!   marker in the run, so a long `struct`/`trait`/`interface` body passes while a long function
//!   body does not. `for<'a>` bounds, `name?:` optional members, and `*const u8` pointer types are
//!   contract syntax and are not counted as control flow.
//! * L3's brace-depth tracking reads every literal form (`"…"`, `'…'`, `` `…` ``, Rust raw strings
//!   `r#"…"#`) and both comment forms (`//`, `/* … */`) so a brace inside a string or a comment is
//!   never mistaken for code depth. A payload whose newlines arrive half literal and half escaped
//!   (`\n`) is normalized before it is measured.

use std::path::PathBuf;
use std::sync::LazyLock;

use panel_protocol::{ViolationEntry, ViolationSource};
use regex::Regex;
use serde::{de::DeserializeOwned, Serialize};

/// Default `max_impl_lines`: a run of 16+ implementation lines is blocked.
pub const DEFAULT_MAX_IMPL_LINES: usize = 15;

/// Placeholder that replaces the bound repository's absolute path.
pub const REPO_ROOT_PLACEHOLDER: &str = "<REPO_ROOT>";

/// Placeholder that replaces the configured global `worktrees_dir`.
pub const WORKTREES_DIR_PLACEHOLDER: &str = "<WORKTREES_DIR>";

/// Placeholder that replaces the developer's home directory.
pub const HOME_PLACEHOLDER: &str = "<HOME>";

/// Deterministic sanitizer settings; they are fixed per bound project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizerConfig {
    /// Absolute path of the bound repository, rewritten to `<REPO_ROOT>`.
    pub repo_root: PathBuf,
    /// Absolute path of the developer's home directory, rewritten to `<HOME>`.
    pub home_dir: PathBuf,
    /// Optional global `worktrees_dir`, rewritten to `<WORKTREES_DIR>`.
    pub worktrees_dir: Option<PathBuf>,
    /// Optional active Stage 2 snapshot or Stage 3 `IntegrationWorktree`, rewritten to `<REPO_ROOT>`.
    pub active_worktree: Option<PathBuf>,
    /// Maximum number of contiguous implementation lines inside one brace body.
    pub max_impl_lines: usize,
    /// Global sanitizer toggle (`false` by default per `ADR-0020` D-S2-4: pass-through).
    pub enabled: bool,
}

impl SanitizerConfig {
    /// Builds a config with the default [`DEFAULT_MAX_IMPL_LINES`] L3 threshold and `enabled = false`.
    pub fn new(repo_root: impl Into<PathBuf>, home_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            home_dir: home_dir.into(),
            worktrees_dir: None,
            active_worktree: None,
            max_impl_lines: DEFAULT_MAX_IMPL_LINES,
            enabled: false,
        }
    }

    /// Enables or disables L1/L2/L3 sanitization and path redaction.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Configures the global `worktrees_dir` to rewrite to `<WORKTREES_DIR>`.
    pub fn with_worktrees_dir(mut self, worktrees_dir: impl Into<PathBuf>) -> Self {
        self.worktrees_dir = Some(worktrees_dir.into());
        self
    }

    /// Configures an active session worktree or snapshot path to rewrite to `<REPO_ROOT>`.
    pub fn with_active_worktree(mut self, active_worktree: impl Into<PathBuf>) -> Self {
        self.active_worktree = Some(active_worktree.into());
        self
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
        if !self.config.enabled {
            return Ok(());
        }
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
        if !self.config.enabled {
            return Vec::new();
        }
        let mut violations = Vec::new();
        self.scrub_node(value, "", &mut violations);
        violations
    }

    /// Normalizes one string most-specific-first: `active_worktree` → `<REPO_ROOT>`,
    /// `repo_root` → `<REPO_ROOT>`, `worktrees_dir` → `<WORKTREES_DIR>`, `home_dir` → `<HOME>`.
    pub fn scrub_str(&self, text: &str) -> String {
        let mut replacements: Vec<(usize, u8, PathBuf, &'static str)> = Vec::new();
        let mut push_path = |priority: u8, path: &PathBuf, placeholder: &'static str| {
            let raw_len = path.to_string_lossy().trim_end_matches(['/', '\\']).len();
            if raw_len > 0 {
                replacements.push((raw_len, priority, path.clone(), placeholder));
            }
            if let Ok(canonical) = path.canonicalize() {
                if canonical != *path {
                    let canon_len = canonical
                        .to_string_lossy()
                        .trim_end_matches(['/', '\\'])
                        .len();
                    if canon_len > 0 {
                        replacements.push((canon_len, priority, canonical, placeholder));
                    }
                }
            }
        };

        if let Some(active) = &self.config.active_worktree {
            push_path(0, active, REPO_ROOT_PLACEHOLDER);
        }
        push_path(1, &self.config.repo_root, REPO_ROOT_PLACEHOLDER);
        if let Some(wt_dir) = &self.config.worktrees_dir {
            push_path(2, wt_dir, WORKTREES_DIR_PLACEHOLDER);
        }
        push_path(3, &self.config.home_dir, HOME_PLACEHOLDER);

        // Most-specific (longest path) first; priority breaks ties.
        replacements.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut out = text.to_string();
        for (_, _, path, placeholder) in replacements {
            out = replace_path(&out, &path, placeholder);
        }
        out
    }

    /// Non-rejecting in-place redaction for post-turn `Last Assistant Message` (`turn_summary`).
    ///
    /// Normalizes host paths (`<REPO_ROOT>`, `<WORKTREES_DIR>`, `<HOME>`), folds `>max_impl_lines`
    /// implementation blocks into `[REDACTED_CODE_BLOCK: <N> lines]`, masks L1 secrets as
    /// `[REDACTED_SECRET]` and L2 private network addresses as `[REDACTED_ADDR]`, and enforces a
    /// `16 KB` (`16,384` UTF-8 byte) tail-preserving cap so trailing questions remain intact.
    pub fn redact_last_assistant_message(&self, raw: &str) -> String {
        if !self.config.enabled {
            return raw.to_string();
        }
        const MAX_BYTES: usize = 16_384;
        const TRUNCATED_HEAD_PREFIX: &str = "[…truncated head, showing last 16 KB]\n";

        let normalized = self.scrub_str(raw).replace("\r\n", "\n");
        let folded = fold_implementation_blocks(&normalized, self.config.max_impl_lines);
        let redacted = redact_l1_l2_in_place(&folded);
        let capped = truncate_tail_utf8(&redacted, MAX_BYTES, TRUNCATED_HEAD_PREFIX);

        // Final safety pass in case head-truncation created a boundary token.
        let final_folded = fold_implementation_blocks(&capped, self.config.max_impl_lines);
        redact_l1_l2_in_place(&final_folded)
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
                // A JSON key is payload text on the way out: `{"ghp_…": "note"}` carries the same
                // credential a value would, so keys are inspected too. They are *not* rewritten,
                // because a key is a field name the receiving type deserializes by, not free text.
                for (key, value) in fields.iter_mut() {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    self.inspect_string(key.as_str(), &child, violations);
                    self.scrub_node(value, &child, violations);
                }
            }
            _ => {}
        }
    }

    /// Inspects one string, reporting every L1/L2/L3 violation it carries.
    ///
    /// Called for each string leaf by [`Self::scrub_node`], and by that same walk for the key that
    /// names an object member.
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

/// Google Cloud API key: `AIza` plus 35 URL-safe characters.
static GCP_API_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").expect("valid GCP key regex"));

/// Slack bot/user/app token: `xoxb-`, `xoxp-`, `xoxa-` plus the id triple.
static SLACK_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bxox[bpa]-[A-Za-z0-9-]{10,}").expect("valid Slack token regex"));

/// GitLab personal access token: `glpat-` plus 20+ URL-safe characters.
static GITLAB_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bglpat-[A-Za-z0-9_-]{20,}").expect("valid GitLab token regex"));

/// Stripe secret or restricted key: `sk_live_` / `rk_live_` plus the key body.
static STRIPE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:sk|rk)_live_[A-Za-z0-9]{16,}").expect("valid Stripe key regex")
});

/// npm access token: `npm_` plus 30+ alphanumerics.
static NPM_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bnpm_[A-Za-z0-9]{30,}").expect("valid npm token regex"));

/// `.env`-style assignment; the value may be quoted with `"` or `'`.
///
/// Quoting is the normal way a `.env` file carries a value with spaces or shell punctuation
/// (`API_SECRET="a b!c"`), so the value alternative accepts a quoted run as one capture.
static ENV_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z_][A-Za-z0-9_.]*)\s*=\s*("[^"]*"|'[^']*'|\S+)"#)
        .expect("valid env-assignment regex")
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
            name: "gcp_api_key",
            matches: |text| first_match(&GCP_API_KEY, text),
        },
        SecretRule {
            name: "slack_token",
            matches: |text| first_match(&SLACK_TOKEN, text),
        },
        SecretRule {
            name: "gitlab_token",
            matches: |text| first_match(&GITLAB_TOKEN, text),
        },
        SecretRule {
            name: "stripe_key",
            matches: |text| first_match(&STRIPE_KEY, text),
        },
        SecretRule {
            name: "npm_token",
            matches: |text| first_match(&NPM_TOKEN, text),
        },
        SecretRule {
            name: "base64_secret",
            matches: base64_secret,
        },
        SecretRule {
            name: "dotenv_secret",
            matches: dotenv_secret,
        },
    ]
}

/// A long Base64/Base64url blob: the alphabet secrets like an AWS Secret Access Key use.
static BASE64_BLOB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z0-9+/]{32,}={0,2}").expect("valid base64 blob regex"));

/// Base64 secrets carrying `/` or `+`, which the path-safe token candidate deliberately drops.
///
/// The classifier is deliberately narrow, because `/` is also the path separator: a blob only counts
/// when it mixes upper case, lower case, and digits, uses at least one `/` or `+`, and is dense enough
/// to be random. A repository path (`<REPO_ROOT>/crates/panelworker/src/…`) has no upper case and no
/// digits, so it can never match.
fn base64_secret(text: &str) -> Option<String> {
    for candidate in BASE64_BLOB.find_iter(text) {
        let blob = candidate.as_str();
        if !blob.contains('/') && !blob.contains('+') {
            continue;
        }
        let has_upper = blob.chars().any(|c| c.is_ascii_uppercase());
        let has_lower = blob.chars().any(|c| c.is_ascii_lowercase());
        let has_digit = blob.chars().any(|c| c.is_ascii_digit());
        if !(has_upper && has_lower && has_digit) {
            continue;
        }
        if shannon_entropy(blob) >= 4.0 {
            return Some(blob.to_string());
        }
    }
    None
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
    // A quoted value is one value: `API_SECRET="a!b"` is the secret `a!b`.
    let unquoted = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(value);
    let lowered = unquoted.to_ascii_lowercase();
    if NON_SECRET_VALUES.contains(&lowered.as_str()) {
        return false;
    }
    if unquoted.chars().count() < 8 || unquoted.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    unquoted.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '_' | '-' | '+' | '/' | '=' | '.' | ':' | '@' | '!' | '$' | '%' | '#' | '?' | '&'
            )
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

/// A Hub-minted entity identifier: a typed prefix plus lower-case hex.
///
/// `panel-hub` mints `project_<16 hex>` (and the same shape for every other entity). That is high
/// entropy by arithmetic but public by construction — it is an identifier the Hub itself handed out,
/// and `RepoBaselineFacts.project_id` is one — so the L1 sweep exempts exactly this shape
/// (`docs/specs/production-hardening-and-fixes.md` P0-4). The prefix is not enough on its own: the
/// suffix must be 8–32 lower-case hex characters, which a random secret almost never is.
static CONTROLLED_ENTITY_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:project|brief|card|ticket|session|cmd|worker)_[0-9a-f]{8,32}$")
        .expect("valid entity-id regex")
});

/// Bridge-minted unmanaged session identifiers (`unmanaged-<uuid>`, `opencode-<uuid>`, etc.).
static UNMANAGED_SESSION_UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:unmanaged|opencode|antigravity|agy)-[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
        .expect("valid unmanaged-session-uuid regex")
});

fn looks_like_opaque_token(token: &str) -> bool {
    let length = token.chars().count();
    // No upper bound: a JWT is routinely longer than 256 characters, and a long credential is
    // *more* dangerous to leak, not less.
    if length < 20 {
        return false;
    }
    if CONTROLLED_ENTITY_ID.is_match(token) || UNMANAGED_SESSION_UUID.is_match(token) {
        // A Hub-minted or bridge-minted public identifier: high entropy, public by design.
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
        if is_blocked_private_ipv4(found.as_str()) {
            push(found.as_str().to_string());
        }
    }
    for found in IPV6_CANDIDATE.find_iter(text) {
        let address = found.as_str();
        // `::1` and `2001:…` are not candidates for the two blocked prefixes.
        if !address.contains("::") && address.matches(':').count() < 2 {
            continue;
        }
        if is_blocked_private_ipv6(address) {
            push(address.to_ascii_lowercase());
        }
    }
    for found in HOST_LIKE.find_iter(text) {
        let host = found.as_str();
        if !is_internal_domain(host) {
            continue;
        }
        if host_suffix(host) == "local" && !is_host_usage(text, found.start(), found.end()) {
            // `.local` is also the suffix of an ordinary config file name (`env.local`,
            // `.env.local`), so the suffix alone is not evidence of a leaked host.
            continue;
        }
        push(host.to_string());
    }
    leaks
}

/// True when the text around `host` shows it being *used* as a host: a port or a path after it, a URL
/// authority in front of it (`https://host`), a credential-terminated scheme, or an mDNS name with a
/// domain in front of it (`nas.home.local`).
fn is_host_usage(text: &str, start: usize, end: usize) -> bool {
    let after = text[end..].chars().next();
    if matches!(after, Some('/') | Some(':')) {
        return true;
    }
    // `before` keeps its slashes: a URL authority ends with `//`, and trimming them first would make
    // that arm unreachable. Only the `@` of `user:pass@host` is dropped, so the `user:pass@` form
    // still reads as an authority.
    let before = text[..start].trim_end_matches('@');
    let authority = before.ends_with(':') || before.ends_with("//");
    let labels = text[start..end]
        .split('.')
        .filter(|label| !label.is_empty())
        .count();
    authority || labels >= 3
}

fn host_suffix(host: &str) -> String {
    host.split('.')
        .rfind(|label| !label.is_empty())
        .map(|label| label.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Every IPv4 range a Work PC must not disclose: RFC1918 private space, the CGNAT block, and the
/// cloud metadata link-local block (`169.254.0.0/16`, which is where `169.254.169.254` lives).
///
/// Loopback `127.0.0.0/8` stays allowed: every `local_ipc` URL on this machine is one, and it says
/// nothing about the corporate network.
fn is_blocked_private_ipv4(candidate: &str) -> bool {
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
        100 => (64..=127).contains(&second), // 100.64.0.0/10 carrier-grade NAT
        169 => second == 254,                // 169.254.0.0/16 link-local, incl. cloud IMDS
        172 => (16..=31).contains(&second),
        192 => second == 168,
        _ => false,
    }
}

/// An IPv6 address candidate: two or more colon-separated groups.
static IPV6_CANDIDATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){2,7}").expect("valid IPv6 candidate regex")
});

/// Unique-local (`fc00::/7`) and link-local (`fe80::/10`) IPv6 addresses: the v6 equivalents of
/// RFC1918 and `169.254.0.0/16`. Global unicast and `::1` stay allowed.
fn is_blocked_private_ipv6(candidate: &str) -> bool {
    let lowered = candidate.to_ascii_lowercase();
    let Some(first_group) = lowered.split(':').next() else {
        return false;
    };
    if first_group.is_empty() {
        return false;
    }
    // `fc00::/7` is any first byte in `fc…`/`fd…`; `fe80::/10` is `fe8…` through `feb…`.
    (first_group.starts_with("fc") || first_group.starts_with("fd"))
        || ["fe8", "fe9", "fea", "feb"]
            .iter()
            .any(|prefix| first_group.starts_with(prefix))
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
/// string would score as one line and pass the redline. Mixed payloads (half the body with real
/// newlines, half escaped) are normalized the same way, so the run is measured as a whole.
fn implementation_blocks(text: &str, max_impl_lines: usize) -> Vec<ImplementationBlock> {
    let normalized;
    let text = if text.contains("\\n") {
        normalized = text.replace("\\r\\n", "\n").replace("\\n", "\n");
        normalized.as_str()
    } else {
        text
    };
    if !text.contains('\n') {
        return Vec::new();
    }

    let mut blocks = brace_blocks(text, max_impl_lines);
    // A brace-less language (Python, Ruby, SQL, Bash) is measured by indentation as well. The scan is
    // not conditioned on the payload being brace-free: a Python function that carries a dict literal,
    // a set, or an f-string contains `{`, and skipping the whole payload because of it left exactly
    // those bodies unmeasured.
    blocks.extend(indented_blocks(text, max_impl_lines));
    blocks
}

fn brace_blocks(text: &str, max_impl_lines: usize) -> Vec<ImplementationBlock> {
    let mut blocks = Vec::new();
    let mut depth: i32 = 0;
    let mut run: Vec<String> = Vec::new();
    let mut run_has_control_flow = false;
    let mut lexer = LexState::default();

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

        let analysed = strip_comment_and_string_literals(raw, &mut lexer);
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

/// Headers that open an indentation-delimited body in a brace-less language.
///
/// Deliberately free of the keywords that only open *brace* bodies (`function`, `switch`, `case`,
/// `do`, `loop`, `begin`): those languages are already measured by [`brace_blocks`], and listing them
/// here would report one body twice.
const INDENTED_BLOCK_KEYWORDS: &[&str] = &[
    "def", "if", "elif", "else", "for", "while", "try", "except", "finally", "with", "SELECT",
    "select", "WHILE",
];

/// One line as the indentation scan sees it: what it says, how deep it is in a brace body, and how far
/// it is indented.
struct ScannedLine<'a> {
    raw: &'a str,
    depth_before: i32,
    indent: usize,
}

/// Blocks delimited by indentation rather than braces: Python, Ruby, SQL, and Bash.
///
/// A header line whose first word is one of [`INDENTED_BLOCK_KEYWORDS`] opens a body; the body is the
/// following run of lines that are more indented (blank lines and lines inside a literal kept) until
/// the indentation returns to the header's. A body longer than `max_impl_lines` that carries a
/// control-flow marker is implementation, exactly like a brace body. A contract-only listing
/// (`def foo(self, a: int) -> int: ...` per line) opens bodies of zero lines, so arbitrarily long
/// interface lists still pass.
///
/// Depth matters twice: a header only opens a body when it is **outside** every brace block (so a
/// `for`/`if` inside a Rust or TypeScript function is not an indentation header), and a line at brace
/// depth is still part of the body it sits in (so a Python dict literal spanning several lines does
/// not end the block it appears in).
fn indented_blocks(text: &str, max_impl_lines: usize) -> Vec<ImplementationBlock> {
    let mut lexer = LexState::default();
    let mut depth = 0i32;
    let mut lines: Vec<ScannedLine<'_>> = Vec::new();
    for raw in text.lines() {
        let analysed = strip_comment_and_string_literals(raw, &mut lexer);
        lines.push(ScannedLine {
            raw,
            depth_before: depth,
            indent: indent_of(raw),
        });
        depth = (depth + brace_delta(analysed.trim())).max(0);
    }

    // `(body start, body end, line count, header)` for every candidate, then only the outermost —
    // a long Python body is reachable from its own `if` headers too, and one body is one finding.
    let mut candidates: Vec<(usize, usize, usize, String)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.raw.trim();
        if trimmed.is_empty() || is_code_fence(trimmed) || is_comment_line(trimmed) {
            continue;
        }
        if line.depth_before != 0 || !opens_indented_block(trimmed) {
            continue;
        }
        let header_indent = line.indent;
        let mut body: Vec<&str> = Vec::new();
        let mut body_end = index + 1;
        for (offset, following) in lines[index + 1..].iter().enumerate() {
            let candidate = following.raw.trim();
            if is_code_fence(candidate) {
                break;
            }
            if candidate.is_empty() {
                continue;
            }
            if following.depth_before == 0 && following.indent <= header_indent {
                break;
            }
            body.push(candidate);
            body_end = index + 1 + offset + 1;
        }
        if body.len() <= max_impl_lines {
            continue;
        }
        if !body
            .iter()
            .any(|line| has_control_flow(&strip_sql_literal(line)))
        {
            continue;
        }
        candidates.push((index + 1, body_end, body.len(), truncate_head(trimmed)));
    }

    candidates.sort_by(|left, right| {
        (left.0, std::cmp::Reverse(left.1)).cmp(&(right.0, std::cmp::Reverse(right.1)))
    });
    let mut blocks = Vec::new();
    let mut reported_through = 0usize;
    for (start, end, line_count, snippet_head) in candidates {
        if start < reported_through {
            // Already covered by the block reported above it.
            continue;
        }
        blocks.push(ImplementationBlock {
            line_count,
            snippet_head,
        });
        reported_through = end;
    }
    blocks
}

/// Replaces contiguous L3 implementation blocks (> `max_impl_lines`) in place with
/// `[REDACTED_CODE_BLOCK: <N> lines]`, preserving surrounding prose and trailing questions.
fn fold_implementation_blocks(text: &str, max_impl_lines: usize) -> String {
    if implementation_blocks(text, max_impl_lines).is_empty() {
        return text.to_string();
    }

    let mut current = if text.contains("\\n") && !text.contains('\n') {
        text.replace("\\r\\n", "\n").replace("\\n", "\n")
    } else {
        text.to_string()
    };

    for _ in 0..8 {
        if implementation_blocks(&current, max_impl_lines).is_empty() {
            break;
        }
        let lines: Vec<&str> = current.lines().collect();
        if lines.is_empty() {
            break;
        }
        let mut spans = brace_block_spans(&lines, max_impl_lines);
        spans.extend(indented_block_spans(&lines, max_impl_lines));
        if spans.is_empty() {
            // Fallback for mixed literal `\n` sequences inside a line.
            if current.contains("\\n") {
                current = current.replace("\\r\\n", "\n").replace("\\n", "\n");
                continue;
            }
            break;
        }

        spans.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        let mut merged: Vec<(usize, usize, usize)> = Vec::new();
        for (start, end, count) in spans {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    if end > last.1 {
                        last.1 = end;
                        last.2 = last.2.max(count);
                    }
                    continue;
                }
            }
            merged.push((start, end, count));
        }

        let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
        let mut cursor = 0usize;
        for (start, end, count) in merged {
            let start = start.min(lines.len().saturating_sub(1));
            let end = end.min(lines.len().saturating_sub(1));
            while cursor < start {
                out_lines.push(lines[cursor].to_string());
                cursor += 1;
            }
            out_lines.push(format!("[REDACTED_CODE_BLOCK: {count} lines]"));
            cursor = end + 1;
        }
        while cursor < lines.len() {
            out_lines.push(lines[cursor].to_string());
            cursor += 1;
        }
        current = out_lines.join("\n");
    }

    current
}

fn brace_block_spans(lines: &[&str], max_impl_lines: usize) -> Vec<(usize, usize, usize)> {
    let mut spans = Vec::new();
    let mut depth: i32 = 0;
    let mut run: Vec<String> = Vec::new();
    let mut run_start: Option<usize> = None;
    let mut run_end: usize = 0;
    let mut run_has_control_flow = false;
    let mut lexer = LexState::default();

    for (idx, raw) in lines.iter().enumerate() {
        let line = raw.trim();
        if is_code_fence(line) {
            continue;
        }
        if depth == 0 {
            if run.len() > max_impl_lines && run_has_control_flow {
                if let Some(start) = run_start {
                    spans.push((start, run_end, run.len()));
                }
            }
            run.clear();
            run_start = None;
            run_has_control_flow = false;
        }

        let analysed = strip_comment_and_string_literals(raw, &mut lexer);
        let trimmed = analysed.trim();
        if depth >= 1
            && !trimmed.is_empty()
            && trimmed.chars().any(|c| c.is_ascii_alphanumeric())
            && !is_comment_line(line)
            && !CONTRACT_DECL.is_match(trimmed)
        {
            if run_start.is_none() {
                run_start = Some(idx);
            }
            run_end = idx;
            run.push(line.to_string());
            if has_control_flow(trimmed) {
                run_has_control_flow = true;
            }
        }

        depth = (depth + brace_delta(trimmed)).max(0);
    }

    if run.len() > max_impl_lines && run_has_control_flow {
        if let Some(start) = run_start {
            spans.push((start, run_end, run.len()));
        }
    }
    spans
}

fn indented_block_spans(lines: &[&str], max_impl_lines: usize) -> Vec<(usize, usize, usize)> {
    let mut lexer = LexState::default();
    let mut depth = 0i32;
    let mut scanned: Vec<ScannedLine<'_>> = Vec::with_capacity(lines.len());
    for raw in lines {
        let analysed = strip_comment_and_string_literals(raw, &mut lexer);
        scanned.push(ScannedLine {
            raw,
            depth_before: depth,
            indent: indent_of(raw),
        });
        depth = (depth + brace_delta(analysed.trim())).max(0);
    }

    let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
    for (index, line) in scanned.iter().enumerate() {
        let trimmed = line.raw.trim();
        if trimmed.is_empty() || is_code_fence(trimmed) || is_comment_line(trimmed) {
            continue;
        }
        if line.depth_before != 0 || !opens_indented_block(trimmed) {
            continue;
        }
        let header_indent = line.indent;
        let mut body: Vec<&str> = Vec::new();
        let mut body_end_idx = index;
        for (offset, following) in scanned[index + 1..].iter().enumerate() {
            let candidate = following.raw.trim();
            if is_code_fence(candidate) {
                break;
            }
            if candidate.is_empty() {
                continue;
            }
            if following.depth_before == 0 && following.indent <= header_indent {
                break;
            }
            body.push(candidate);
            body_end_idx = index + 1 + offset;
        }
        if body.len() <= max_impl_lines {
            continue;
        }
        if !body.iter().any(|l| has_control_flow(&strip_sql_literal(l))) {
            continue;
        }
        candidates.push((index + 1, body_end_idx, body.len()));
    }
    candidates
}

fn redact_l1_l2_in_place(input: &str) -> String {
    let mut text = input.to_string();
    for _ in 0..64 {
        let mut changed = false;
        for rule in l1_rules() {
            if let Some(found) = (rule.matches)(&text) {
                if !found.is_empty() {
                    text = text.replacen(&found, "[REDACTED_SECRET]", 1);
                    changed = true;
                }
            }
        }
        if let Some(found) = high_entropy_token(&text) {
            if !found.is_empty() {
                text = text.replacen(&found, "[REDACTED_SECRET]", 1);
                changed = true;
            }
        }
        for leak in private_network_leaks(&text) {
            if !leak.is_empty() {
                text = text.replacen(&leak, "[REDACTED_ADDR]", 1);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    text
}

fn truncate_tail_utf8(text: &str, max_bytes: usize, prefix: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let budget = max_bytes.saturating_sub(prefix.len());
    let mut start = text.len().saturating_sub(budget);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("{prefix}{}", &text[start..])
}

fn opens_indented_block(trimmed: &str) -> bool {
    let first_word = trimmed
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .find(|word| !word.is_empty())
        .unwrap_or_default();
    if !INDENTED_BLOCK_KEYWORDS.contains(&first_word) {
        return false;
    }
    // A declaration that opens and closes on one line (`def f(): ...`) has no body to measure.
    !trimmed.ends_with("...")
}

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

/// Drops SQL string literals so a quoted `'if'` inside a `SELECT` is not read as control flow.
fn strip_sql_literal(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_string = false;
    for c in line.chars() {
        if c == '\'' {
            in_string = !in_string;
            out.push(' ');
            continue;
        }
        if !in_string {
            out.push(c);
        }
    }
    out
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
/// statement forms `let mut ` / `const `. Four of those are narrowed so contract syntax stays
/// exempt:
///
/// * `for<'a> Fn(&'a str)` is a higher-ranked trait bound, not a loop, so `for` followed by `<` does
///   not count;
/// * `name?: string` is a TypeScript optional member, so `?` followed by `:` does not count;
/// * `*const u8` is a pointer type, not a `const` declaration, so `const` is matched
///   word-bounded and ignored when it follows a `*`;
/// * a `const` declaration at type level (`const MAX: u32 = 15;`) is skipped by [`CONTRACT_DECL`],
///   and the marker only fires on `const` inside a brace body.
fn has_control_flow(line: &str) -> bool {
    if line.contains(".await") || contains_propagation_operator(line) {
        return true;
    }
    if line.contains("let mut ") {
        return true;
    }
    // Word-bounded, and never a pointer type: `*const u8` in a Rust signature is a type, not a
    // `const` declaration.
    if let Some(at) = find_standalone(line, "const") {
        let before = line[..at].trim_end().chars().next_back();
        if !matches!(before, Some('*') | Some('.')) {
            return true;
        }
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

/// Lexical state that outlives one line: `/* … */` blocks span lines.
#[derive(Debug, Default)]
struct LexState {
    in_block_comment: bool,
}

/// Drops comments and string literals so brace counting and marker detection never see prose or the
/// contents of a literal.
///
/// Every literal form the classifier meets is handled, because each one can carry a brace that would
/// otherwise be counted as code depth and hide a real implementation body:
///
/// * `"…"` double-quoted strings (with `\` escapes) and `'…'` single-quoted ones;
/// * `` `…` `` template literals (a `${…}` placeholder is part of the literal);
/// * Rust raw strings, `r"…"`, `r#"…"#`, `br##"…"##`;
/// * `//` line comments and `/* … */` block comments, the latter across lines.
///
/// A `'` is only a literal start when a closing `'` follows on the same line and the text between
/// them cannot be a Rust lifetime (`&'a str`, `for<'a>`), so lifetimes keep their braces.
fn strip_comment_and_string_literals(line: &str, state: &mut LexState) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut index = 0usize;

    while index < chars.len() {
        let c = chars[index];
        if state.in_block_comment {
            if c == '*' && chars.get(index + 1) == Some(&'/') {
                state.in_block_comment = false;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }

        if c == '/' && chars.get(index + 1) == Some(&'*') {
            state.in_block_comment = true;
            index += 2;
            out.push(' ');
            continue;
        }
        if c == '/' && chars.get(index + 1) == Some(&'/') {
            break;
        }
        if let Some(end) = raw_string_end(&chars, index) {
            out.push(' ');
            index = end;
            continue;
        }
        if c == '"' || c == '`' {
            out.push(' ');
            index = quoted_literal_end(&chars, index, c);
            continue;
        }
        if c == '\'' {
            if let Some(end) = single_quoted_literal_end(&chars, index) {
                out.push(' ');
                index = end;
                continue;
            }
            out.push(c);
            index += 1;
            continue;
        }
        out.push(c);
        index += 1;
    }
    out
}

/// The end index (exclusive) of the raw string starting at `start`, or `None` if there is none.
///
/// Shapes: `r"…"`, `r#"…"#`, `br", `br#"…"#`. The prefix must not continue an identifier, so an
/// ordinary name ending in `r` (`var"x"` never occurs) cannot be mistaken for one.
fn raw_string_end(chars: &[char], start: usize) -> Option<usize> {
    let mut cursor = start;
    let mut bytes_prefix = false;
    if chars.get(cursor) == Some(&'b') {
        bytes_prefix = true;
        cursor += 1;
    }
    if chars.get(cursor) != Some(&'r') {
        return None;
    }
    if start > 0 {
        let previous = chars[start - 1];
        if previous.is_alphanumeric() || previous == '_' {
            return None;
        }
    }
    cursor += 1;
    let hash_start = cursor;
    while chars.get(cursor) == Some(&'#') {
        cursor += 1;
    }
    let hashes = cursor - hash_start;
    if chars.get(cursor) != Some(&'"') {
        // `r#` may also open a Rust reserved identifier (`r#match`): not a string.
        return None;
    }
    let _ = bytes_prefix;
    cursor += 1;
    while cursor < chars.len() {
        if chars[cursor] == '"'
            && (0..hashes).all(|offset| chars.get(cursor + 1 + offset) == Some(&'#'))
        {
            return Some(cursor + 1 + hashes);
        }
        cursor += 1;
    }
    Some(chars.len())
}

/// The end index (exclusive) of the `quote`-delimited literal starting at `start`.
fn quoted_literal_end(chars: &[char], start: usize, quote: char) -> usize {
    let mut cursor = start + 1;
    while cursor < chars.len() {
        match chars[cursor] {
            '\\' => cursor += 2,
            c if c == quote => return cursor + 1,
            _ => cursor += 1,
        }
    }
    chars.len()
}

/// The end index of a single-quoted literal, or `None` when the quote opens a Rust lifetime.
///
/// A lifetime (`&'a str`, `for<'a> fn`) has no closing quote on the line, and a line that carries
/// several lifetimes has `&`/`<`/`>`/`;` between them — neither shape is a string literal.
fn single_quoted_literal_end(chars: &[char], start: usize) -> Option<usize> {
    let mut cursor = start + 1;
    while cursor < chars.len() {
        match chars[cursor] {
            '\\' => cursor += 2,
            '\'' => {
                let content = &chars[start + 1..cursor];
                let lifetime_like = content.iter().any(|c| matches!(c, '&' | '<' | '>' | ';'));
                return (!lifetime_like).then_some(cursor + 1);
            }
            _ => cursor += 1,
        }
    }
    None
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
        Sanitizer::new(SanitizerConfig::new(REPO_ROOT, HOME).with_enabled(true))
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
        let sanitizer = Sanitizer::new(SanitizerConfig::new("/srv/panel", HOME).with_enabled(true));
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
        let permissive = Sanitizer::new(
            SanitizerConfig::new(REPO_ROOT, HOME)
                .with_max_impl_lines(64)
                .with_enabled(true),
        );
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

    // -- P0-4: Hub-minted entity identifiers are not secrets -----------------

    /// `panel-hub` mints `project_<16 hex>` ids (and the same shape for every other entity). Such
    /// an id is high entropy by the L1 sweep's arithmetic but is public by construction, so it must
    /// never block a baseline scan (`docs/specs/production-hardening-and-fixes.md` P0-4).
    #[test]
    fn l1_lets_hub_minted_entity_identifiers_through() {
        for id in [
            "project_0c79b19a95a84841",
            "brief_9f3a1c2b7d4e5f60",
            "card_0c79b19a95a84841",
            "ticket_a1b2c3d4e5f60718",
            "session_0123456789abcdef",
            "cmd_deadbeefcafebabe",
            "worker_0123456789abcdef",
            "project_0123456789abcdef0123456789abcdef",
        ] {
            let mut payload = envelope_with(&format!("scanned {id} for the baseline"));
            assert!(
                violations_of(&mut payload).is_empty(),
                "{id} is a Hub-minted identifier, not a secret"
            );
        }

        // The exemption is the identifier *shape*, not the prefix: a look-alike with secret-grade
        // content behind the prefix is still a credential.
        let mut payload =
            envelope_with("scanned project_Zk3vB9mZx2Lp7RtW1YcHn6Dd for the baseline");
        assert_eq!(
            violations_of(&mut payload).len(),
            1,
            "a non-hex suffix is not a Hub-minted id"
        );
    }

    // -- P1-4 / P2-1: L1 hardening -------------------------------------------

    #[test]
    fn l1_catches_quoted_dotenv_secrets() {
        for secret in [
            "API_SECRET=\"s3cr3t-value-9\"",
            "PASSWORD='hunter2-super-secret'",
            "CLIENT_SECRET=\"a1b2c3d4e5f6\"",
            "AWS_PRIVATE_KEY=\"MIIEowIBAAKCAQEAz9\"",
        ] {
            let mut payload = envelope_with(&format!(".env line: {secret}"));
            match single_violation(&mut payload) {
                SanitizerViolation::SecretDetected { rule_name, .. } => {
                    assert_eq!(rule_name, "dotenv_secret", "for {secret}");
                }
                other => panic!("expected SecretDetected for {secret}, got {other:?}"),
            }
        }
    }

    #[test]
    fn l1_catches_dotenv_values_carrying_shell_punctuation() {
        for secret in ["APP_PASSWORD=hunter2!$%#?&", "DB_PASSWORD='p@ss!word&?#'"] {
            let mut payload = envelope_with(&format!("export {secret}"));
            assert!(
                !violations_of(&mut payload).is_empty(),
                "{secret} is a quoted secret and must be blocked"
            );
        }
    }

    /// A Base64 secret uses the `/` and `+` alphabet, so it is exactly the shape the path-safe token
    /// candidate drops; AWS Secret Access Keys are 40 such characters.
    #[test]
    fn l1_catches_base64_secrets_that_carry_path_separators() {
        let mut payload =
            envelope_with("the AWS secret key wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY leaked");
        match single_violation(&mut payload) {
            SanitizerViolation::SecretDetected { rule_name, .. } => {
                assert_eq!(rule_name, "base64_secret")
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }

        // A deep repository path is slash-separated text, not a Base64 blob.
        let mut allowed =
            envelope_with("<REPO_ROOT>/crates/panelworker/src/drivers/telemetryx/streamreader.rs");
        assert!(violations_of(&mut allowed).is_empty());
    }

    #[test]
    fn l1_catches_long_jwts_past_the_old_length_ceiling() {
        let header = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
        let claims = "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ";
        let signature = "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let jwt = format!("{header}.{claims}.{signature}");
        assert!(
            jwt.chars().count() > 100,
            "a real JWT is long: {}",
            jwt.len()
        );

        let long_claims = claims.repeat(3);
        let long_jwt = format!("{header}.{long_claims}.{signature}");
        assert!(
            long_jwt.chars().count() > 256,
            "the fixture must exceed the removed 256-character ceiling: {}",
            long_jwt.len()
        );

        for token in [jwt, long_jwt] {
            let mut payload = envelope_with(&format!("Authorization used {token} for one call"));
            match single_violation(&mut payload) {
                SanitizerViolation::SecretDetected { rule_name, .. } => {
                    assert_eq!(
                        rule_name,
                        "high_entropy_token",
                        "for a {}-char JWT",
                        token.len()
                    )
                }
                other => panic!("expected SecretDetected for a JWT, got {other:?}"),
            }
        }
    }

    #[test]
    fn l1_detects_gcp_slack_gitlab_stripe_and_npm_tokens() {
        for (secret, rule) in [
            ("AIzaSyD-9tSrke72PouQMnMX-a7eZSW0jkFMBWY", "gcp_api_key"),
            (
                "xoxb-123456789012-1234567890123-AbCdEfGhIjKlMnOpQrStUvWx",
                "slack_token",
            ),
            ("glpat-Zx9vB2mQ4rT7wY1pL6nK", "gitlab_token"),
            ("rk_live_51H8xQ2LmNoPqRsTuVwXyZ012", "stripe_key"),
            ("npm_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8", "npm_token"),
        ] {
            let mut payload = envelope_with(&format!("deploy used {secret} today"));
            match single_violation(&mut payload) {
                SanitizerViolation::SecretDetected { rule_name, .. } => {
                    assert_eq!(rule_name, rule, "for {secret}")
                }
                other => panic!("expected SecretDetected for {secret}, got {other:?}"),
            }
        }
    }

    /// A credential pasted as a JSON *key* is outbound text like any other, so the L1 sweep reads
    /// keys too — otherwise `{"ghp_…": "note"}` would leave the workstation.
    #[test]
    fn l1_inspects_json_object_keys_as_well_as_values() {
        let mut value = serde_json::json!({
            "ghp_0123456789abcdefghijABCDEFGHIJ012345": "rotated yesterday",
            "summary": "clean"
        });
        let violations = sanitizer().scrub_value(&mut value);
        assert_eq!(violations.len(), 1, "{violations:?}");
        match &violations[0] {
            SanitizerViolation::SecretDetected { rule_name, .. } => {
                assert_eq!(rule_name, "github_token")
            }
            other => panic!("expected SecretDetected, got {other:?}"),
        }
        // The key itself must survive: the payload is still deserializeable into its own type.
        assert!(value.get("summary").is_some());
    }

    // -- P1-4 / P2-1: L2 hardening -------------------------------------------

    #[test]
    fn l2_blocks_cgnat_and_cloud_metadata_link_local_addresses() {
        for leaked in ["100.64.0.7", "100.127.255.254", "169.254.169.254"] {
            let mut payload = envelope_with(&format!("service reachable at {leaked}:8080"));
            match single_violation(&mut payload) {
                SanitizerViolation::PrivateNetworkLeak {
                    matched_host_or_ip, ..
                } => assert_eq!(matched_host_or_ip, leaked),
                other => panic!("expected PrivateNetworkLeak for {leaked}, got {other:?}"),
            }
        }

        // Just outside the CGNAT block, and a public address: still allowed.
        for allowed in ["100.63.255.255", "100.128.0.1", "169.255.0.1"] {
            let mut payload = envelope_with(&format!("listen on {allowed}"));
            assert!(
                violations_of(&mut payload).is_empty(),
                "{allowed} must not be treated as a private range"
            );
        }
    }

    #[test]
    fn l2_blocks_ipv6_ula_and_link_local_addresses() {
        for leaked in ["fc00::1", "fd12:3456:789a::1", "fe80::1", "FE80::abcd"] {
            let mut payload = envelope_with(&format!("service reachable at [{leaked}]:8080"));
            match single_violation(&mut payload) {
                SanitizerViolation::PrivateNetworkLeak {
                    matched_host_or_ip, ..
                } => assert_eq!(matched_host_or_ip, leaked.to_lowercase()),
                other => panic!("expected PrivateNetworkLeak for {leaked}, got {other:?}"),
            }
        }

        for allowed in ["2001:4860:4860::8888", "::1"] {
            let mut payload = envelope_with(&format!("listen on [{allowed}]"));
            assert!(
                violations_of(&mut payload).is_empty(),
                "{allowed} is a public (or loopback) address"
            );
        }
    }

    /// `.local` is both an mDNS suffix and a very common file-name suffix (`.env.local`), so the
    /// suffix alone is not evidence of a leaked host: the surrounding text has to show host usage.
    #[test]
    fn l2_lets_benign_local_filenames_through_but_catches_local_hosts() {
        for benign in [
            "keep env.local out of git",
            "the .env.local file is gitignored",
            "load config/env.local for local overrides",
            "copied settings.local before running",
        ] {
            let mut payload = envelope_with(benign);
            assert!(
                violations_of(&mut payload).is_empty(),
                "{benign:?} names a file, not a host"
            );
        }

        for leaked in [
            "mirror at printer.local/v2",
            "http://build.local:8080/status",
            "http://nas.home.local/share",
        ] {
            let mut payload = envelope_with(leaked);
            assert!(
                !violations_of(&mut payload).is_empty(),
                "{leaked:?} leaks an internal host"
            );
        }
    }

    // -- P2-1: L3 hardening --------------------------------------------------

    /// Brace-depth tracking has to survive every literal form Rust, JS, and SQL actually use, or a
    /// brace inside a string is counted as code depth and the real body is never measured.
    #[test]
    fn l3_ignores_braces_inside_single_quoted_backtick_raw_strings_and_block_comments() {
        let mut lines = vec!["fn settle(queue: &mut Queue) -> Result<(), Error> {".to_string()];
        for index in 0..18 {
            lines.push(format!("    let row{index} = load({index})?;"));
        }
        lines.push("    Ok(())".to_string());
        lines.push("}".to_string());
        let body = format!(
            "```rust\n/* the contract this body implements:\n   {{ let mut stash = 1; }}\n*/\n{}\n",
            lines.join("\n")
        );

        let mut payload = envelope_with(&body);
        assert!(
            matches!(
                single_violation(&mut payload),
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "a block comment must not be counted as a brace body"
        );

        // The same body preceded by literals carrying unbalanced braces stays measurable.
        let with_literals = format!(
            "```rust\nlet raw = r#\"{{ not code }}\"#;\nlet single = '{{';\nlet tpl = `${{a}} {{`;\n{}\n```",
            lines.join("\n")
        );
        let mut payload = envelope_with(&with_literals);
        match single_violation(&mut payload) {
            SanitizerViolation::ImplementationCodeBlock { line_count, .. } => assert_eq!(
                line_count, 19,
                "the measured body is the function lines, not the literals above them"
            ),
            other => panic!("literal braces must not shift the depth: {other:?}"),
        }
    }

    #[test]
    fn l3_counts_mixed_literal_and_escaped_newlines() {
        let mut lines = vec!["fn settle() -> Result<(), Error> {".to_string()];
        for index in 0..9 {
            lines.push(format!("    let row{index} = load({index})?;"));
        }
        // Half the body arrives with real newlines, half with escaped ones.
        let first = lines.join("\n");
        let second = (9..18)
            .map(|index| format!("    let row{index} = load({index})?;"))
            .collect::<Vec<_>>()
            .join("\\n");
        let mixed = format!("{first}\\n{second}\\n    Ok(())\\n}}");

        let mut payload = envelope_with(&mixed);
        assert!(
            matches!(
                single_violation(&mut payload),
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "20 implementation lines with mixed escaping are one long body"
        );
    }

    /// Not every language has braces. A >15-line `def`/`if`/`for` body in Python, Ruby, SQL, or
    /// Bash is implementation too, so the classifier measures an indented block as well.
    #[test]
    fn l3_rejects_long_implementation_blocks_in_brace_less_languages() {
        let mut python = vec!["def settle(orders, queue):".to_string()];
        python.push("    total = queue.pending_total()".to_string());
        for index in 0..16 {
            python.push(format!("    if order[{index}].cancelled:"));
            python.push(format!("        queue.release(order[{index}].id)"));
        }
        python.push("    return total".to_string());
        let python_body = format!("```python\n{}\n```", python.join("\n"));
        let mut payload = envelope_with(&python_body);
        assert!(
            matches!(
                single_violation(&mut payload),
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "a long Python body is implementation"
        );

        let mut bash = vec![r#"for file in "$@"; do"#.to_string()];
        for index in 0..16 {
            bash.push(format!(
                "  if [ -f \"$file\" ]; then echo \"line {index}\"; fi"
            ));
        }
        bash.push("done".to_string());
        let bash_body = format!("```bash\n{}\n```", bash.join("\n"));
        let mut payload = envelope_with(&bash_body);
        assert!(
            matches!(
                single_violation(&mut payload),
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "a long Bash body is implementation"
        );
    }

    /// A brace-less body that happens to carry braces — a Python dict literal, a set, an f-string —
    /// is still measured. Conditioning the indentation scan on the payload being brace-free let
    /// exactly those bodies through.
    #[test]
    fn l3_measures_a_brace_less_body_that_carries_braces() {
        let mut python = vec![
            "def settle(orders, queue):".to_string(),
            "    config = {\"retries\": 3, \"mode\": \"fast\"}".to_string(),
        ];
        for index in 0..16 {
            python.push(format!("    if order[{index}].cancelled:"));
            python.push(format!("        log(f\"skipped {{order[{index}].id}}\")"));
        }
        python.push("    return config".to_string());
        let body = format!("```python\n{}\n```", python.join("\n"));
        assert!(body.contains('{'), "the fixture carries braces on purpose");

        let mut payload = envelope_with(&body);
        match single_violation(&mut payload) {
            SanitizerViolation::ImplementationCodeBlock { line_count, .. } => assert!(
                line_count > DEFAULT_MAX_IMPL_LINES,
                "line_count was {line_count}"
            ),
            other => panic!("a Python body with a dict literal is implementation: {other:?}"),
        }

        // The same for Ruby, whose blocks end with `end` rather than by dedenting to a keyword.
        let mut ruby = vec![
            "def settle(orders)".to_string(),
            "  config = { retries: 3 }".to_string(),
            "  orders.each do |order|".to_string(),
        ];
        for index in 0..16 {
            ruby.push(format!("    if order[{index}].cancelled"));
            ruby.push(format!("      log(\"skipped #{{order[{index}].id}}\")"));
        }
        ruby.push("    end".to_string());
        ruby.push("  end".to_string());
        ruby.push("end".to_string());
        let ruby_body = format!("```ruby\n{}\n```", ruby.join("\n"));
        let mut payload = envelope_with(&ruby_body);
        assert!(
            matches!(
                single_violation(&mut payload),
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "a Ruby body with a hash literal is implementation"
        );
    }

    /// One long body is one finding: the indentation scan must not re-report the body a brace scan
    /// already reported (a `for`/`if` inside a Rust or TypeScript function is not an indentation
    /// header).
    #[test]
    fn l3_reports_a_braced_implementation_body_exactly_once() {
        let mut payload = envelope_with(IMPLEMENTATION_BLOCK);
        let violation = single_violation(&mut payload);
        assert!(
            matches!(
                violation,
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "one body, one violation: {violation:?}"
        );

        let mut lines = vec!["function settle(queue) {".to_string()];
        for index in 0..18 {
            lines.push(format!("  if (queue.pending({index})) {{"));
            lines.push(format!("    queue.commit({index});"));
            lines.push("  }".to_string());
        }
        lines.push("}".to_string());
        let body = format!("```js\n{}\n```", lines.join("\n"));
        let mut payload = envelope_with(&body);
        assert!(
            matches!(
                single_violation(&mut payload),
                SanitizerViolation::ImplementationCodeBlock { .. }
            ),
            "a JavaScript body is reported by the brace scan alone"
        );
    }

    /// `*const u8` is a pointer type, not a `const` declaration: a 40-line contract that mentions it
    /// must stay contract syntax.
    #[test]
    fn l3_does_not_mistake_a_const_pointer_type_for_a_const_declaration() {
        let mut lines = vec!["pub struct Slice {".to_string()];
        for index in 0..24 {
            lines.push(format!("    pub field{index}: *const u8,"));
        }
        lines.push("}".to_string());
        let body = format!("```rust\n{}\n```", lines.join("\n"));

        let mut payload = envelope_with(&body);
        assert!(
            violations_of(&mut payload).is_empty(),
            "`*const u8` is a type, not control flow: {:?}",
            violations_of(&mut payload)
        );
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

    #[test]
    fn open_question_recommended_and_domain_doc_draft_are_scrubbed_and_validated() {
        let sanitizer = sanitizer();
        let mut long_impl = String::from("fn run() {\n");
        for i in 0..17 {
            long_impl.push_str(&format!("    if x == {i} {{ return; }}\n"));
        }
        long_impl.push('}');

        let mut question = panel_protocol::OpenQuestion {
            question_id: "q1".to_string(),
            question: "Which path?".to_string(),
            options: vec!["A".to_string()],
            mandatory: true,
            answer: None,
            recommended: Some(format!(
                "Use {REPO_ROOT}/GLOSSARY.md and ghp_1234567890abcdef1234567890abcdef1234"
            )),
            allow_custom_answer: true,
        };
        let err = sanitizer.scrub_and_validate(&mut question).unwrap_err();
        assert_eq!(
            question.recommended.as_deref(),
            Some("Use <REPO_ROOT>/GLOSSARY.md and ghp_1234567890abcdef1234567890abcdef1234")
        );
        assert!(err
            .violations()
            .iter()
            .any(|v| v.field_path() == "recommended" && v.code() == "sanitizer.secret_detected"));

        let mut draft = panel_protocol::DomainDocDraft {
            glossary_updates: vec![panel_protocol::GlossaryEntryDraft {
                term: "Term".to_string(),
                definition: format!("At 192.168.1.10 in {REPO_ROOT}/docs"),
                section: None,
            }],
            adr_drafts: vec![panel_protocol::AdrDraft {
                filename: "0016-test.md".to_string(),
                title: "ADR 0016".to_string(),
                status: "proposed".to_string(),
                context: long_impl,
                decision: "Keep clean.".to_string(),
                consequences: vec![],
            }],
        };
        let err = sanitizer.scrub_and_validate(&mut draft).unwrap_err();
        assert_eq!(
            draft.glossary_updates[0].definition,
            "At 192.168.1.10 in <REPO_ROOT>/docs"
        );
        let paths: Vec<(&str, &str)> = err
            .violations()
            .iter()
            .map(|v| (v.field_path(), v.code()))
            .collect();
        assert!(paths.contains(&(
            "glossary_updates[0].definition",
            "sanitizer.private_network_leak"
        )));
        assert!(paths.contains(&(
            "adr_drafts[0].context",
            "sanitizer.implementation_code_block"
        )));
    }

    #[test]
    fn normalizes_worktrees_dir_and_active_worktree_most_specific_first() {
        // Case 1: worktrees_dir outside $HOME (e.g. /data/panel-wt)
        let wt_dir = "/data/panel-wt";
        let active_wt = "/data/panel-wt/proj-1/brief-1-integration";
        let s1 = Sanitizer::new(
            SanitizerConfig::new(REPO_ROOT, HOME)
                .with_worktrees_dir(wt_dir)
                .with_active_worktree(active_wt),
        );
        let input1 = format!(
            "worktree={active_wt}/crates/foo.rs root={wt_dir}/other repo={REPO_ROOT}/src home={HOME}/.panel"
        );
        assert_eq!(
            s1.scrub_str(&input1),
            "worktree=<REPO_ROOT>/crates/foo.rs root=<WORKTREES_DIR>/other repo=<REPO_ROOT>/src home=<HOME>/.panel"
        );

        // Case 2: worktrees_dir inside $HOME (must beat <HOME>)
        let home_wt = "/home/alice/.panel/worktrees";
        let home_snap = "/home/alice/.panel/worktrees/proj-1/brief-1-stage2-explore-r1";
        let s2 = Sanitizer::new(
            SanitizerConfig::new(REPO_ROOT, HOME)
                .with_worktrees_dir(home_wt)
                .with_active_worktree(home_snap),
        );
        let input2 =
            format!("snap={home_snap}/src/lib.rs wt={home_wt}/proj-2 home={HOME}/notes.txt");
        assert_eq!(
            s2.scrub_str(&input2),
            "snap=<REPO_ROOT>/src/lib.rs wt=<WORKTREES_DIR>/proj-2 home=<HOME>/notes.txt"
        );
    }

    #[test]
    fn redact_last_assistant_message_folds_l1_l2_l3_and_truncates_tail_16kb() {
        let sanitizer = Sanitizer::new(SanitizerConfig::new(REPO_ROOT, HOME).with_enabled(true));
        let mut body_lines = Vec::new();
        body_lines.push("```rust".to_string());
        body_lines.push("fn scan_repo() {".to_string());
        for idx in 0..22 {
            body_lines.push(format!("    if idx == {idx} {{ return; }}"));
        }
        body_lines.push("}".to_string());
        body_lines.push("```".to_string());

        let huge_head = "A".repeat(18_000);
        let raw = format!(
            "{huge_head}\nChecked {REPO_ROOT}/src/main.rs with key sk-1234567890abcdef123456 on 192.168.1.10.\n{}\nShould I apply plan A or plan B?",
            body_lines.join("\n")
        );

        let redacted = sanitizer.redact_last_assistant_message(&raw);
        assert!(redacted.len() <= 16_384);
        assert!(redacted.starts_with("[…truncated head, showing last 16 KB]\n"));
        assert!(redacted.contains("<REPO_ROOT>/src/main.rs"));
        assert!(redacted.contains("[REDACTED_SECRET]"));
        assert!(redacted.contains("[REDACTED_ADDR]"));
        assert!(redacted.contains("[REDACTED_CODE_BLOCK:"));
        assert!(redacted.ends_with("Should I apply plan A or plan B?"));
        assert!(!redacted.contains("sk-1234567890abcdef123456"));
        assert!(!redacted.contains("192.168.1.10"));

        let mut payload = serde_json::json!({ "turn_summary": redacted });
        assert!(sanitizer.scrub_value(&mut payload).is_empty());
    }

    #[test]
    fn default_disabled_sanitizer_passes_everything_through() {
        let cfg = SanitizerConfig::new(REPO_ROOT, HOME);
        assert!(!cfg.enabled);
        let sanitizer = Sanitizer::new(cfg);

        let mut body_lines = vec!["fn f() {".to_string()];
        for i in 0..20 {
            body_lines.push(format!("    if x == {i} {{ return; }}"));
        }
        body_lines.push("}".to_string());
        let code_block = body_lines.join("\n");

        let mut payload = serde_json::json!({
            "brief_id": "brief_12345678-1234-1234-1234-1234567890ab",
            "fixture": "1.case_input_fixtures_source",
            "smoke": "0003-real-agent-smoke.md",
            "secret": "sk-1234567890abcdef1234567890",
            "path": format!("{REPO_ROOT}/src/lib.rs"),
            "code": code_block,
        });
        let original = payload.clone();
        assert!(sanitizer.scrub_and_validate(&mut payload).is_ok());
        assert_eq!(payload, original);

        let raw_msg = format!(
            "Checked {REPO_ROOT}/src/lib.rs brief_12345678-1234-1234-1234-1234567890ab sk-1234567890abcdef1234567890\n{}",
            original["code"].as_str().unwrap()
        );
        assert_eq!(sanitizer.redact_last_assistant_message(&raw_msg), raw_msg);
    }
}
