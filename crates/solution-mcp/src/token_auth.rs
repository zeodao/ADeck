//! Domain C Bearer Token authentication and per-token concurrency quota.
//!
//! `solution-mcp` is reachable from the internet side but is credential-isolated from
//! `panel-hub`'s other two domains: a Web session cookie and a Worker `Node Token` (Domain B)
//! are both meaningless here. Only an `McpToken` whose SHA-256 hash is configured in this
//! [`TokenRegistry`] authenticates.
//!
//! Each token also carries a `max_concurrent_jobs` quota. A caller takes a [`JobPermit`] before a
//! job is enqueued and the permit is released when the job finishes, so the quota limits compute
//! in flight, not requests per second: an over-quota caller is answered `429 Too Many Requests`
//! until one of its jobs completes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

/// How many characters a lowercase hex SHA-256 digest has.
pub const TOKEN_SHA256_HEX_LEN: usize = 64;

/// Lowercase hex SHA-256 of `input`, the only form in which a token secret is stored.
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Why a configured token was refused at registration time.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenConfigError {
    /// The identifier is empty, so no diagnostic line could name the credential.
    #[error("token_id must not be empty")]
    EmptyTokenId,
    /// The stored hash is not a SHA-256 digest in hex; a wrong-length or non-hex value can never
    /// match a caller, so registering it would silently create a dead credential.
    #[error(
        "token `{token_id}`'s sha256 must be {TOKEN_SHA256_HEX_LEN} hex characters, found {found:?}"
    )]
    MalformedHash {
        /// The credential being registered.
        token_id: String,
        /// What the operator supplied.
        found: String,
    },
}

/// One configured Domain C credential.
///
/// Only the SHA-256 hash of the token is kept, mirroring how `panel-hub` stores a Worker
/// `Node Token`: the plaintext exists on the caller's side only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTokenConfig {
    /// Stable token identifier, used for audit records and quota accounting.
    pub token_id: String,
    /// Lowercase hex SHA-256 of the token secret.
    pub token_sha256: String,
    /// How many jobs this token may have in flight at once.
    pub max_concurrent_jobs: usize,
}

impl McpTokenConfig {
    /// Configures a token from its hash.
    pub fn new(
        token_id: impl Into<String>,
        token_sha256: impl Into<String>,
        max_concurrent_jobs: usize,
    ) -> Self {
        Self {
            token_id: token_id.into(),
            token_sha256: token_sha256.into(),
            max_concurrent_jobs,
        }
    }

    /// Configures a token from the plaintext secret, hashing it immediately.
    pub fn from_plaintext(
        token_id: impl Into<String>,
        token: &str,
        max_concurrent_jobs: usize,
    ) -> Self {
        Self::new(token_id, sha256_hex(token), max_concurrent_jobs)
    }
}

/// Why a bearer credential was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenAuthError {
    /// No `Authorization` header at all.
    #[error("missing Authorization header")]
    MissingCredentials,
    /// The header is present but is not a `Bearer` credential.
    #[error("Authorization header is not a Bearer credential")]
    NotBearerScheme,
    /// The bearer token is not a configured `solution-mcp` token. A Worker `Node Token` or a
    /// token of any other domain lands here too: Domain C knows only its own hashes.
    #[error("bearer token is not a configured solution-mcp (Domain C) credential")]
    UnknownToken,
    /// The token exists but has been revoked.
    #[error("token `{0}` has been revoked")]
    RevokedToken(String),
}

/// Why a token may not start another job right now.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("token `{token_id}` already has {max_concurrent_jobs} jobs in flight")]
pub struct QuotaExceeded {
    /// The saturated token.
    pub token_id: String,
    /// Its configured `max_concurrent_jobs`.
    pub max_concurrent_jobs: usize,
}

#[derive(Debug)]
struct TokenEntry {
    token_id: String,
    token_sha256: String,
    max_concurrent_jobs: usize,
    active_jobs: AtomicUsize,
    revoked: AtomicBool,
}

#[derive(Default)]
struct RegistryTables {
    by_hash: HashMap<String, Arc<TokenEntry>>,
    by_id: HashMap<String, Arc<TokenEntry>>,
}

/// The set of Domain C credentials `solution-mcp` accepts, plus their live quota counters.
#[derive(Default)]
pub struct TokenRegistry {
    tables: Mutex<RegistryTables>,
}

impl TokenRegistry {
    /// An empty registry: every request is unauthorized until a token is registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a token, refusing an unregisterable configuration.
    ///
    /// A 64-character hex hash is the only secret form this registry can ever match, so the value is
    /// validated and lowercased before it is stored: an uppercase digest pasted from a hex dump used
    /// to register a credential that could never authenticate, which reads as a client bug.
    ///
    /// Registering an existing `token_id` again **removes the old hash first**, so rotating a token
    /// revokes the previous secret instead of leaving it live forever in `by_hash`.
    pub fn try_register(&mut self, config: McpTokenConfig) -> Result<(), TokenConfigError> {
        if config.token_id.is_empty() {
            return Err(TokenConfigError::EmptyTokenId);
        }
        let normalized = config.token_sha256.trim().to_ascii_lowercase();
        if normalized.len() != TOKEN_SHA256_HEX_LEN
            || !normalized.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(TokenConfigError::MalformedHash {
                token_id: config.token_id,
                found: config.token_sha256,
            });
        }

        let entry = Arc::new(TokenEntry {
            token_id: config.token_id,
            token_sha256: normalized,
            max_concurrent_jobs: config.max_concurrent_jobs,
            active_jobs: AtomicUsize::new(0),
            revoked: AtomicBool::new(false),
        });

        let tables = self
            .tables
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner());
        // Rotation: the old secret must stop working the moment the new one is configured.
        if let Some(previous) = tables.by_id.get(&entry.token_id) {
            let stale = previous.token_sha256.clone();
            tables.by_hash.remove(&stale);
        }
        tables
            .by_hash
            .insert(entry.token_sha256.clone(), Arc::clone(&entry));
        tables.by_id.insert(entry.token_id.clone(), entry);
        Ok(())
    }

    /// Registers a token, dropping a configuration this registry cannot match.
    ///
    /// The infallible form exists because a caller that only wants `"this token works"` (a test, a
    /// fixture) should not have to handle a `Result`; the binary uses [`Self::try_register`] so an
    /// operator's typo is a startup failure rather than a silently dead credential.
    pub fn register(&mut self, config: McpTokenConfig) {
        if let Err(error) = self.try_register(config) {
            eprintln!(
                "{} refused a token configuration: {error}",
                crate::diagnostics::PREFIX
            );
        }
    }

    /// True when no Domain C token is registered, so every request would answer `401`.
    ///
    /// The binary reports this at startup instead of failing: an operator may legitimately boot the
    /// server before the Hub's token is known.
    pub fn is_empty(&self) -> bool {
        self.tables
            .lock()
            .map(|tables| tables.by_hash.is_empty())
            .unwrap_or(false)
    }

    /// Revokes a token. Its next request is refused with [`TokenAuthError::RevokedToken`];
    /// in-flight jobs are allowed to finish.
    pub fn revoke(&self, token_id: &str) {
        let tables = self
            .tables
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = tables.by_id.get(token_id) {
            entry.revoked.store(true, Ordering::SeqCst);
        }
    }

    /// Verifies an `Authorization` header value and returns a [`AuthGrant`] for its token.
    pub fn authenticate(&self, authorization: Option<&str>) -> Result<AuthGrant, TokenAuthError> {
        let header = authorization.ok_or(TokenAuthError::MissingCredentials)?;
        let (scheme, secret) = header
            .split_once(' ')
            .ok_or(TokenAuthError::NotBearerScheme)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(TokenAuthError::NotBearerScheme);
        }
        let secret = secret.trim();
        if secret.is_empty() {
            return Err(TokenAuthError::MissingCredentials);
        }

        let hash = sha256_hex(secret);
        let entry = {
            let tables = self
                .tables
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            tables
                .by_hash
                .get(&hash)
                .cloned()
                .ok_or(TokenAuthError::UnknownToken)?
        };

        if entry.revoked.load(Ordering::SeqCst) {
            return Err(TokenAuthError::RevokedToken(entry.token_id.clone()));
        }

        Ok(AuthGrant { entry })
    }
}

/// An authenticated Domain C caller, and the handle for taking jobs from its quota.
#[derive(Clone, Debug)]
pub struct AuthGrant {
    entry: Arc<TokenEntry>,
}

impl AuthGrant {
    /// The token identifier, for audit records and job bookkeeping.
    pub fn token_id(&self) -> &str {
        &self.entry.token_id
    }

    /// How many jobs this token may have in flight.
    pub fn max_concurrent_jobs(&self) -> usize {
        self.entry.max_concurrent_jobs
    }

    /// How many jobs this token currently has in flight.
    pub fn active_jobs(&self) -> usize {
        self.entry.active_jobs.load(Ordering::SeqCst)
    }

    /// Takes one concurrency slot, or reports that the token is over quota.
    ///
    /// The slot is returned when the [`JobPermit`] is dropped, which the job manager does as soon
    /// as the job reaches `succeeded` or `failed`.
    pub fn try_acquire(&self) -> Result<JobPermit, QuotaExceeded> {
        let mut current = self.entry.active_jobs.load(Ordering::SeqCst);
        loop {
            if current >= self.entry.max_concurrent_jobs {
                return Err(QuotaExceeded {
                    token_id: self.entry.token_id.clone(),
                    max_concurrent_jobs: self.entry.max_concurrent_jobs,
                });
            }
            match self.entry.active_jobs.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Ok(JobPermit {
                        entry: Arc::clone(&self.entry),
                    })
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// One occupied concurrency slot of a token's quota.
#[derive(Debug)]
pub struct JobPermit {
    entry: Arc<TokenEntry>,
}

impl JobPermit {
    /// The token that owns this slot.
    pub fn token_id(&self) -> &str {
        &self.entry.token_id
    }
}

impl Drop for JobPermit {
    fn drop(&mut self) {
        self.entry.active_jobs.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Domain C credential: the only kind of bearer this server accepts.
    const MCP_TOKEN: &str = "mcp_live_0f3a9c27b1";

    /// A Domain B credential: a `panel-hub` Worker `Node Token`, which must never open this door.
    const WORKER_NODE_TOKEN: &str = "node_wsl_01_4d8e1c6b92";

    fn registry() -> TokenRegistry {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext("hub-client-a", MCP_TOKEN, 2));
        registry
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    #[test]
    fn sha256_hex_matches_a_known_digest() {
        // Independent oracle: the published SHA-256 of "abc".
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn configured_mcp_token_authenticates_as_domain_c() {
        let grant = registry()
            .authenticate(Some(&bearer(MCP_TOKEN)))
            .expect("the configured MCP token authenticates");

        assert_eq!(grant.token_id(), "hub-client-a");
        assert_eq!(grant.max_concurrent_jobs(), 2);
    }

    #[test]
    fn missing_authorization_header_is_rejected() {
        assert_eq!(
            registry().authenticate(None).unwrap_err(),
            TokenAuthError::MissingCredentials
        );
    }

    #[test]
    fn non_bearer_scheme_is_rejected() {
        assert_eq!(
            registry()
                .authenticate(Some(&format!("Basic {MCP_TOKEN}")))
                .unwrap_err(),
            TokenAuthError::NotBearerScheme
        );
    }

    #[test]
    fn worker_node_token_is_rejected() {
        assert_eq!(
            registry()
                .authenticate(Some(&bearer(WORKER_NODE_TOKEN)))
                .unwrap_err(),
            TokenAuthError::UnknownToken
        );
    }

    #[test]
    fn revoked_token_is_rejected() {
        let registry = registry();
        registry.revoke("hub-client-a");

        assert_eq!(
            registry.authenticate(Some(&bearer(MCP_TOKEN))).unwrap_err(),
            TokenAuthError::RevokedToken("hub-client-a".to_string())
        );
    }

    #[test]
    fn quota_admits_max_concurrent_jobs_then_blocks() {
        let registry = registry();
        let grant = registry
            .authenticate(Some(&bearer(MCP_TOKEN)))
            .expect("authenticated");

        let first = grant.try_acquire().expect("slot 1 of 2");
        let second = grant.try_acquire().expect("slot 2 of 2");
        assert_eq!(grant.active_jobs(), 2);

        assert_eq!(
            grant.try_acquire().unwrap_err(),
            QuotaExceeded {
                token_id: "hub-client-a".to_string(),
                max_concurrent_jobs: 2,
            }
        );

        drop(first);
        assert_eq!(grant.active_jobs(), 1);
        drop(grant.try_acquire().expect("the freed slot is reusable"));
        drop(second);
        assert_eq!(grant.active_jobs(), 0);
    }

    #[test]
    fn quotas_are_tracked_per_token() {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext("hub-client-a", MCP_TOKEN, 1));
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-b",
            "mcp_live_77",
            1,
        ));

        let a = registry
            .authenticate(Some(&bearer(MCP_TOKEN)))
            .expect("authenticated");
        let b = registry
            .authenticate(Some(&bearer("mcp_live_77")))
            .expect("authenticated");

        let _held = a.try_acquire().expect("a's only slot");
        assert!(a.try_acquire().is_err(), "a is at its quota");
        assert!(b.try_acquire().is_ok(), "a's saturation never blocks b");
    }

    #[test]
    fn a_hash_must_be_sixty_four_hex_characters() {
        let mut registry = TokenRegistry::new();

        for malformed in ["", "abc", &"z".repeat(64), &"a".repeat(63), &"a".repeat(65)] {
            let refused = registry
                .try_register(McpTokenConfig::new("hub-client-a", malformed, 1))
                .expect_err("a hash that can never match is refused at registration");
            assert!(
                matches!(refused, TokenConfigError::MalformedHash { .. }),
                "{malformed:?} -> {refused:?}"
            );
        }
        assert!(registry.is_empty(), "nothing was registered");

        registry
            .try_register(McpTokenConfig::new("hub-client-a", "A".repeat(64), 1))
            .expect("an uppercase digest is normalised, not refused");
        assert!(!registry.is_empty());
    }

    #[test]
    fn an_empty_token_id_is_refused() {
        let mut registry = TokenRegistry::new();

        assert_eq!(
            registry
                .try_register(McpTokenConfig::new("", "a".repeat(64), 1))
                .unwrap_err(),
            TokenConfigError::EmptyTokenId
        );
    }

    #[test]
    fn an_uppercase_digest_authenticates_after_normalisation() {
        let mut registry = TokenRegistry::new();
        let digest = sha256_hex(MCP_TOKEN);
        registry
            .try_register(McpTokenConfig::new(
                "hub-client-a",
                digest.to_uppercase(),
                1,
            ))
            .expect("accepted");

        let grant = registry
            .authenticate(Some(&bearer(MCP_TOKEN)))
            .expect("the lowercase form the caller's secret hashes to now matches");

        assert_eq!(grant.token_id(), "hub-client-a");
    }

    #[test]
    fn re_registering_a_token_id_revokes_the_previous_hash() {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext("hub-client-a", MCP_TOKEN, 4));
        assert!(registry.authenticate(Some(&bearer(MCP_TOKEN))).is_ok());

        // Rotation: the same token_id with a new secret.
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            "mcp_live_rotated",
            2,
        ));

        assert_eq!(
            registry.authenticate(Some(&bearer(MCP_TOKEN))).unwrap_err(),
            TokenAuthError::UnknownToken,
            "the retired secret stops working the moment the new one is configured"
        );
        let grant = registry
            .authenticate(Some(&bearer("mcp_live_rotated")))
            .expect("the new secret authenticates");
        assert_eq!(grant.max_concurrent_jobs(), 2);
    }

    #[test]
    fn the_infallible_register_never_installs_a_dead_credential() {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::new("hub-client-a", "not-a-digest", 1));

        assert!(
            registry.is_empty(),
            "a malformed hash is dropped, not stored"
        );
        assert_eq!(
            registry.authenticate(Some(&bearer(MCP_TOKEN))).unwrap_err(),
            TokenAuthError::UnknownToken
        );
    }
}
