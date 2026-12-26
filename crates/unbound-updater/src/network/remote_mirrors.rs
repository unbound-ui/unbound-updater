use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use unbound_updater_core::ManifestSignatureVerifier;
use url::Url;

use crate::error::{UpdaterError, UpdaterResult};
use crate::network::mirror::{
    BUILTIN_GITHUB_MATCH_HOSTS, BUILTIN_GITHUB_MIRROR_ID_PREFIX,
    BUILTIN_GITHUB_RELEASE_MATCH_HOSTS, UrlMirrorRule,
};
use crate::network::profile::{read_file_bounded_no_symlink, write_file_atomic_private};

pub const SIGNED_MIRRORS_SCHEMA_VERSION: u32 = 1;
pub const MAX_SIGNED_MIRRORS_BYTES: usize = 256 * 1024;
pub const MAX_SIGNED_MIRRORS_CACHE_BYTES: usize = MAX_SIGNED_MIRRORS_BYTES + 4 * 1024;
pub const MAX_SIGNED_MIRROR_RULES: usize = 32;
pub const MAX_SIGNED_MIRROR_MATCH_PATTERNS: usize = 16;
pub const MAX_SIGNED_MIRROR_ID_LEN: usize = 128;
pub const MAX_SIGNED_MIRROR_NAME_LEN: usize = 256;
pub const MAX_SIGNED_MIRROR_TARGET_LEN: usize = 2048;
pub const MAX_SIGNED_MIRROR_PATTERN_LEN: usize = 128;
pub const MAX_SIGNED_MIRROR_PUBLISHED_AT_LEN: usize = 64;
pub const SIGNED_MIRROR_SIGNATURE_HEX_LEN: usize = 128;
pub const DEFAULT_SIGNED_MIRRORS_CACHE_TTL_SECS: u64 = 6 * 3600;
pub const MIN_SIGNED_MIRRORS_CACHE_TTL_SECS: u64 = 60;
pub const MAX_SIGNED_MIRRORS_CACHE_TTL_SECS: u64 = 7 * 24 * 3600;
const SIGNED_MIRRORS_DOMAIN_PREFIX: &[u8] = b"unbound-mirror-catalog-v1\n";

#[must_use]
pub const fn clamp_signed_mirrors_cache_ttl_secs(ttl_secs: u64) -> u64 {
    if ttl_secs < MIN_SIGNED_MIRRORS_CACHE_TTL_SECS {
        MIN_SIGNED_MIRRORS_CACHE_TTL_SECS
    } else if ttl_secs > MAX_SIGNED_MIRRORS_CACHE_TTL_SECS {
        MAX_SIGNED_MIRRORS_CACHE_TTL_SECS
    } else {
        ttl_secs
    }
}

#[must_use]
pub const fn clamp_signed_mirrors_cache_ttl(ttl: Duration) -> Duration {
    Duration::from_secs(clamp_signed_mirrors_cache_ttl_secs(ttl.as_secs()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedMirrorCatalog {
    pub schema_version: u32,
    pub revision: u64,
    pub published_at: String,
    pub mirrors: Vec<UrlMirrorRule>,
    pub signature_ed25519: String,
}

#[derive(Serialize)]
struct CanonicalMirrorCatalogPayload<'a> {
    schema_version: u32,
    revision: u64,
    published_at: &'a str,
    mirrors: &'a [UrlMirrorRule],
}

impl SignedMirrorCatalog {
    pub fn canonical_signing_bytes(&self) -> UpdaterResult<Vec<u8>> {
        let payload = CanonicalMirrorCatalogPayload {
            schema_version: self.schema_version,
            revision: self.revision,
            published_at: &self.published_at,
            mirrors: &self.mirrors,
        };
        let estimated_cap = SIGNED_MIRRORS_DOMAIN_PREFIX
            .len()
            .saturating_add(128)
            .saturating_add(self.mirrors.len().saturating_mul(256))
            .min(MAX_SIGNED_MIRRORS_BYTES);
        let mut bytes = Vec::with_capacity(estimated_cap);
        bytes.extend_from_slice(SIGNED_MIRRORS_DOMAIN_PREFIX);
        serde_json::to_writer(&mut bytes, &payload).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "failed to serialize canonical mirror catalog payload: {err}"
            ))
        })?;
        Ok(bytes)
    }

    pub fn parse_and_verify_reader<R: Read>(
        reader: R,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        let mut buf = Vec::new();
        let limit = (MAX_SIGNED_MIRRORS_BYTES as u64).saturating_add(1);
        reader.take(limit).read_to_end(&mut buf)?;
        Self::parse_and_verify(&buf, verifier)
    }

    pub fn load_from_path_verified(
        path: &Path,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        let (bytes, _, _) = read_file_bounded_no_symlink(path, MAX_SIGNED_MIRRORS_BYTES)?;
        Self::parse_and_verify(&bytes, verifier)
    }

    pub fn parse_and_verify(
        raw_bytes: &[u8],
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        if raw_bytes.is_empty() {
            return Err(UpdaterError::InvalidConfig(
                "signed mirror catalog payload is empty".to_string(),
            ));
        }
        if raw_bytes.len() > MAX_SIGNED_MIRRORS_BYTES {
            return Err(UpdaterError::InvalidConfig(format!(
                "signed mirror catalog exceeds max size ({} > {} bytes)",
                raw_bytes.len(),
                MAX_SIGNED_MIRRORS_BYTES
            )));
        }

        let catalog: Self = serde_json::from_slice(raw_bytes).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "failed to parse signed mirror catalog JSON: {err}"
            ))
        })?;

        catalog.verify(verifier)?;
        Ok(catalog)
    }

    pub fn verify(&self, verifier: &dyn ManifestSignatureVerifier) -> UpdaterResult<()> {
        if self.schema_version != SIGNED_MIRRORS_SCHEMA_VERSION {
            return Err(UpdaterError::InvalidConfig(format!(
                "unsupported signed mirror catalog schema_version {} (expected {})",
                self.schema_version, SIGNED_MIRRORS_SCHEMA_VERSION
            )));
        }
        if self.revision == 0 {
            return Err(UpdaterError::InvalidConfig(
                "signed mirror catalog revision must be >= 1".to_string(),
            ));
        }
        let published_at = self.published_at.trim();
        if published_at.is_empty() {
            return Err(UpdaterError::InvalidConfig(
                "signed mirror catalog published_at cannot be empty".to_string(),
            ));
        }
        if self.published_at.len() > MAX_SIGNED_MIRROR_PUBLISHED_AT_LEN
            || contains_control_chars(&self.published_at)
        {
            return Err(UpdaterError::InvalidConfig(format!(
                "signed mirror catalog published_at exceeds max length ({MAX_SIGNED_MIRROR_PUBLISHED_AT_LEN} bytes) or contains control characters"
            )));
        }
        if self.mirrors.is_empty() {
            return Err(UpdaterError::InvalidConfig(
                "signed mirror catalog must contain at least one mirror rule".to_string(),
            ));
        }
        if self.mirrors.len() > MAX_SIGNED_MIRROR_RULES {
            return Err(UpdaterError::InvalidConfig(format!(
                "signed mirror catalog has too many mirror rules ({} > {})",
                self.mirrors.len(),
                MAX_SIGNED_MIRROR_RULES
            )));
        }

        let signature = self.signature_ed25519.trim();
        if signature.is_empty() {
            return Err(UpdaterError::InvalidConfig(
                "signed mirror catalog signature_ed25519 is missing".to_string(),
            ));
        }
        if signature.len() != SIGNED_MIRROR_SIGNATURE_HEX_LEN
            || !signature.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(UpdaterError::InvalidConfig(format!(
                "signed mirror catalog signature_ed25519 must be {SIGNED_MIRROR_SIGNATURE_HEX_LEN} hex characters"
            )));
        }

        for rule in &self.mirrors {
            if rule.id.len() > MAX_SIGNED_MIRROR_ID_LEN || contains_control_chars(&rule.id) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule id exceeds max length ({MAX_SIGNED_MIRROR_ID_LEN} bytes) or contains control characters"
                )));
            }
            if rule.name.len() > MAX_SIGNED_MIRROR_NAME_LEN || contains_control_chars(&rule.name) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` name exceeds max length ({MAX_SIGNED_MIRROR_NAME_LEN} bytes) or contains control characters",
                    rule.id
                )));
            }
            if rule.target.len() > MAX_SIGNED_MIRROR_TARGET_LEN
                || contains_control_chars(&rule.target)
            {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` target exceeds max length ({MAX_SIGNED_MIRROR_TARGET_LEN} bytes) or contains control characters",
                    rule.id
                )));
            }
            if rule.match_patterns.len() > MAX_SIGNED_MIRROR_MATCH_PATTERNS {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` has too many match_patterns ({} > {MAX_SIGNED_MIRROR_MATCH_PATTERNS})",
                    rule.id,
                    rule.match_patterns.len()
                )));
            }
            for pattern in &rule.match_patterns {
                if pattern.len() > MAX_SIGNED_MIRROR_PATTERN_LEN || contains_control_chars(pattern)
                {
                    return Err(UpdaterError::InvalidConfig(format!(
                        "remote mirror rule `{}` match pattern exceeds max length ({MAX_SIGNED_MIRROR_PATTERN_LEN} bytes) or contains control characters",
                        rule.id
                    )));
                }
            }
        }

        let canonical = self.canonical_signing_bytes()?;
        verifier.verify(&canonical, signature).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "signed mirror catalog Ed25519 signature verification failed: {err}"
            ))
        })?;

        let mut seen_ids = HashSet::with_capacity(self.mirrors.len());
        for rule in &self.mirrors {
            if rule.name.trim().is_empty() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` name cannot be empty",
                    rule.id
                )));
            }
            if !rule.id.starts_with(BUILTIN_GITHUB_MIRROR_ID_PREFIX) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` must start with `{BUILTIN_GITHUB_MIRROR_ID_PREFIX}`",
                    rule.id
                )));
            }
            if !seen_ids.insert(rule.id.as_str()) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "duplicate remote mirror rule id `{}`",
                    rule.id
                )));
            }

            let parsed_target = Url::parse(rule.target.trim()).map_err(|err| {
                UpdaterError::InvalidUrl(format!(
                    "invalid remote mirror target `{}` for `{}`: {err}",
                    rule.target, rule.id
                ))
            })?;
            if parsed_target.scheme() != "https" {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` target must use https:// (got `{}`)",
                    rule.id,
                    parsed_target.scheme()
                )));
            }
            if parsed_target.host_str().is_none() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` target must specify a valid host",
                    rule.id
                )));
            }
            if !parsed_target.username().is_empty() || parsed_target.password().is_some() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` target must not embed credentials",
                    rule.id
                )));
            }

            if rule.match_patterns.is_empty() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` must specify allowed GitHub match_patterns",
                    rule.id
                )));
            }
            for pattern in &rule.match_patterns {
                if !is_allowed_github_match_host(pattern) {
                    return Err(UpdaterError::InvalidConfig(format!(
                        "remote mirror rule `{}` contains non-whitelisted host pattern `{pattern}`",
                        rule.id
                    )));
                }
            }
            if let Err(err) = rule.validate() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "remote mirror rule `{}` failed rule validation: {err}",
                    rule.id
                )));
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedMirrorCatalogCacheEntry {
    pub fetched_at_unix_secs: u64,
    pub ttl_secs: u64,
    pub catalog: SignedMirrorCatalog,
}

impl SignedMirrorCatalogCacheEntry {
    #[must_use]
    pub const fn new(
        catalog: SignedMirrorCatalog,
        fetched_at_unix_secs: u64,
        ttl_secs: u64,
    ) -> Self {
        Self {
            fetched_at_unix_secs,
            ttl_secs: clamp_signed_mirrors_cache_ttl_secs(ttl_secs),
            catalog,
        }
    }

    #[must_use]
    pub const fn effective_ttl_secs(&self) -> u64 {
        clamp_signed_mirrors_cache_ttl_secs(self.ttl_secs)
    }

    #[must_use]
    pub const fn is_fresh_at(&self, now_unix_secs: u64) -> bool {
        if now_unix_secs < self.fetched_at_unix_secs {
            return false;
        }
        now_unix_secs - self.fetched_at_unix_secs < self.effective_ttl_secs()
    }

    pub fn parse_and_verify(
        raw_bytes: &[u8],
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        if raw_bytes.is_empty() {
            return Err(UpdaterError::InvalidConfig(
                "signed mirror catalog cache payload is empty".to_string(),
            ));
        }
        if raw_bytes.len() > MAX_SIGNED_MIRRORS_CACHE_BYTES {
            return Err(UpdaterError::InvalidConfig(format!(
                "signed mirror catalog cache exceeds max size ({} > {MAX_SIGNED_MIRRORS_CACHE_BYTES} bytes)",
                raw_bytes.len()
            )));
        }

        let entry: Self = serde_json::from_slice(raw_bytes).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "failed to parse signed mirror catalog cache JSON: {err}"
            ))
        })?;

        entry.validate_ttl()?;
        entry.catalog.verify(verifier)?;
        Ok(entry)
    }

    pub fn load_from_path(
        path: &Path,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        let (bytes, _, _) = read_file_bounded_no_symlink(path, MAX_SIGNED_MIRRORS_CACHE_BYTES)?;
        Self::parse_and_verify(&bytes, verifier)
    }

    pub fn save_to_path(
        &self,
        path: &Path,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<()> {
        self.validate_ttl()?;
        self.catalog.verify(verifier)?;
        let serialized = serde_json::to_vec(self).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "failed to serialize signed mirror catalog cache JSON: {err}"
            ))
        })?;
        if serialized.len() > MAX_SIGNED_MIRRORS_CACHE_BYTES {
            return Err(UpdaterError::InvalidConfig(format!(
                "serialized signed mirror catalog cache exceeds max size ({} > {MAX_SIGNED_MIRRORS_CACHE_BYTES} bytes)",
                serialized.len()
            )));
        }
        write_file_atomic_private(path, &serialized)
    }

    fn validate_ttl(&self) -> UpdaterResult<()> {
        if self.ttl_secs < MIN_SIGNED_MIRRORS_CACHE_TTL_SECS
            || self.ttl_secs > MAX_SIGNED_MIRRORS_CACHE_TTL_SECS
        {
            return Err(UpdaterError::InvalidConfig(format!(
                "signed mirror catalog cache ttl_secs {} is outside allowed range {}..={}",
                self.ttl_secs, MIN_SIGNED_MIRRORS_CACHE_TTL_SECS, MAX_SIGNED_MIRRORS_CACHE_TTL_SECS
            )));
        }
        Ok(())
    }
}

fn contains_control_chars(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn is_allowed_github_match_host(host: &str) -> bool {
    let normalized = host.trim();
    BUILTIN_GITHUB_MATCH_HOSTS
        .iter()
        .chain(BUILTIN_GITHUB_RELEASE_MATCH_HOSTS.iter())
        .any(|allowed| allowed.eq_ignore_ascii_case(normalized))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::signature::Ed25519ManifestVerifier;

    static REMOTE_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = REMOTE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "unbound-updater-remote-mirrors-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_signing_key(seed_byte: u8) -> (SigningKey, Ed25519ManifestVerifier) {
        let signing_key = SigningKey::from_bytes(&[seed_byte; 32]);
        let pub_bytes = signing_key.verifying_key().to_bytes();
        let verifier = Ed25519ManifestVerifier::from_public_key_bytes(pub_bytes)
            .expect("test public key should be valid");
        (signing_key, verifier)
    }

    fn sign_catalog(catalog: &mut SignedMirrorCatalog, signing_key: &SigningKey) {
        let canonical = catalog
            .canonical_signing_bytes()
            .expect("canonical bytes should serialize");
        let sig = signing_key.sign(&canonical);
        let mut hex = String::with_capacity(128);
        for b in sig.to_bytes() {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        catalog.signature_ed25519 = hex;
    }

    fn sample_catalog(revision: u64) -> SignedMirrorCatalog {
        SignedMirrorCatalog {
            schema_version: SIGNED_MIRRORS_SCHEMA_VERSION,
            revision,
            published_at: "2026-12-13T12:00:00Z".to_string(),
            mirrors: UrlMirrorRule::builtin_github_mirrors(),
            signature_ed25519: String::new(),
        }
    }

    #[test]
    fn valid_signed_catalog_verifies_successfully() {
        let (sk, verifier) = test_signing_key(0x2a);
        let mut catalog = sample_catalog(1);
        sign_catalog(&mut catalog, &sk);
        let raw = serde_json::to_vec(&catalog).unwrap();

        let verified = SignedMirrorCatalog::parse_and_verify(&raw, &verifier)
            .expect("valid signed catalog must verify");
        assert_eq!(verified.revision, 1);
        assert_eq!(verified.mirrors.len(), catalog.mirrors.len());
    }

    #[test]
    fn tampered_mirror_target_is_rejected() {
        let (sk, verifier) = test_signing_key(0x2b);
        let mut catalog = sample_catalog(2);
        sign_catalog(&mut catalog, &sk);
        catalog.mirrors[0].target = "https://evil.example.com/".to_string();
        let raw = serde_json::to_vec(&catalog).unwrap();

        let err = SignedMirrorCatalog::parse_and_verify(&raw, &verifier)
            .expect_err("tampered catalog must fail signature verification");
        assert!(err.to_string().contains("signature"));
    }

    #[test]
    fn wrong_key_and_missing_signature_are_rejected() {
        let (sk, _) = test_signing_key(0x2c);
        let (_, other_verifier) = test_signing_key(0x2d);
        let mut catalog = sample_catalog(1);
        sign_catalog(&mut catalog, &sk);
        let raw = serde_json::to_vec(&catalog).unwrap();

        assert!(SignedMirrorCatalog::parse_and_verify(&raw, &other_verifier).is_err());

        catalog.signature_ed25519.clear();
        let unsigned_raw = serde_json::to_vec(&catalog).unwrap();
        assert!(SignedMirrorCatalog::parse_and_verify(&unsigned_raw, &other_verifier).is_err());
    }

    #[test]
    fn non_https_target_is_rejected_even_when_signed() {
        let (sk, verifier) = test_signing_key(0x2e);
        let mut catalog = sample_catalog(1);
        catalog.mirrors[0].target = "http://insecure.mirror.example/".to_string();
        sign_catalog(&mut catalog, &sk);
        let raw = serde_json::to_vec(&catalog).unwrap();

        let err = SignedMirrorCatalog::parse_and_verify(&raw, &verifier)
            .expect_err("non-HTTPS target must be rejected");
        assert!(err.to_string().contains("https://"));
    }

    #[test]
    fn non_whitelisted_host_and_non_builtin_id_are_rejected() {
        let (sk, verifier) = test_signing_key(0x2f);

        let mut bad_host = sample_catalog(1);
        bad_host.mirrors[0].match_patterns = vec!["example.com".to_string()];
        sign_catalog(&mut bad_host, &sk);
        let err = SignedMirrorCatalog::parse_and_verify(
            &serde_json::to_vec(&bad_host).unwrap(),
            &verifier,
        )
        .expect_err("non-whitelisted host must be rejected");
        assert!(err.to_string().contains("non-whitelisted"));

        let mut bad_id = sample_catalog(1);
        bad_id.mirrors[0].id = "custom-hijack".to_string();
        sign_catalog(&mut bad_id, &sk);
        let err =
            SignedMirrorCatalog::parse_and_verify(&serde_json::to_vec(&bad_id).unwrap(), &verifier)
                .expect_err("non-builtin id must be rejected");
        assert!(err.to_string().contains(BUILTIN_GITHUB_MIRROR_ID_PREFIX));
    }

    #[test]
    fn zero_revision_and_unknown_schema_are_rejected() {
        let (sk, verifier) = test_signing_key(0x30);

        let mut zero_rev = sample_catalog(0);
        sign_catalog(&mut zero_rev, &sk);
        assert!(
            SignedMirrorCatalog::parse_and_verify(
                &serde_json::to_vec(&zero_rev).unwrap(),
                &verifier
            )
            .is_err()
        );

        let mut bad_schema = sample_catalog(1);
        bad_schema.schema_version = 99;
        sign_catalog(&mut bad_schema, &sk);
        assert!(
            SignedMirrorCatalog::parse_and_verify(
                &serde_json::to_vec(&bad_schema).unwrap(),
                &verifier
            )
            .is_err()
        );
    }

    #[test]
    fn oversized_payload_and_reader_are_rejected_fail_closed() {
        let (_, verifier) = test_signing_key(0x31);
        let oversized = vec![b' '; MAX_SIGNED_MIRRORS_BYTES + 1];
        let err = SignedMirrorCatalog::parse_and_verify(&oversized, &verifier)
            .expect_err("oversized byte slice must be rejected");
        assert!(err.to_string().contains("exceeds max size"));

        let err_reader =
            SignedMirrorCatalog::parse_and_verify_reader(Cursor::new(&oversized), &verifier)
                .expect_err("oversized reader must be rejected");
        assert!(err_reader.to_string().contains("exceeds max size"));
    }

    #[test]
    fn field_length_pattern_count_signature_hex_and_embedded_credentials_are_rejected() {
        let (sk, verifier) = test_signing_key(0x32);

        let mut too_many = sample_catalog(1);
        let template = too_many.mirrors[0].clone();
        too_many.mirrors.clear();
        for idx in 0..=MAX_SIGNED_MIRROR_RULES {
            let mut rule = template.clone();
            rule.id = format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}node-{idx}");
            too_many.mirrors.push(rule);
        }
        sign_catalog(&mut too_many, &sk);
        let err = SignedMirrorCatalog::parse_and_verify(
            &serde_json::to_vec(&too_many).unwrap(),
            &verifier,
        )
        .expect_err("too many mirror rules must be rejected");
        assert!(err.to_string().contains("too many mirror rules"));

        let mut bad_published = sample_catalog(1);
        bad_published.published_at = "2".repeat(MAX_SIGNED_MIRROR_PUBLISHED_AT_LEN + 1);
        sign_catalog(&mut bad_published, &sk);
        assert!(
            SignedMirrorCatalog::parse_and_verify(
                &serde_json::to_vec(&bad_published).unwrap(),
                &verifier
            )
            .is_err()
        );

        let mut bad_sig = sample_catalog(1);
        bad_sig.signature_ed25519 = "zzzz".to_string();
        let err = SignedMirrorCatalog::parse_and_verify(
            &serde_json::to_vec(&bad_sig).unwrap(),
            &verifier,
        )
        .expect_err("malformed hex signature must fail fast");
        assert!(err.to_string().contains("128 hex"));

        let mut long_target = sample_catalog(1);
        long_target.mirrors[0].target = format!(
            "https://mirror.example/{}",
            "a".repeat(MAX_SIGNED_MIRROR_TARGET_LEN)
        );
        sign_catalog(&mut long_target, &sk);
        assert!(
            SignedMirrorCatalog::parse_and_verify(
                &serde_json::to_vec(&long_target).unwrap(),
                &verifier
            )
            .is_err()
        );

        let mut creds_target = sample_catalog(1);
        creds_target.mirrors[0].target = "https://user:pass@mirror.example/".to_string();
        sign_catalog(&mut creds_target, &sk);
        let err = SignedMirrorCatalog::parse_and_verify(
            &serde_json::to_vec(&creds_target).unwrap(),
            &verifier,
        )
        .expect_err("target with embedded credentials must be rejected");
        assert!(err.to_string().contains("credentials"));

        let mut too_many_patterns = sample_catalog(1);
        too_many_patterns.mirrors[0].match_patterns =
            vec!["github.com".to_string(); MAX_SIGNED_MIRROR_MATCH_PATTERNS + 1];
        sign_catalog(&mut too_many_patterns, &sk);
        let err = SignedMirrorCatalog::parse_and_verify(
            &serde_json::to_vec(&too_many_patterns).unwrap(),
            &verifier,
        )
        .expect_err("too many match_patterns must be rejected");
        assert!(err.to_string().contains("match_patterns"));
    }

    #[test]
    fn cache_entry_enforces_ttl_bounds_freshness_signature_and_no_symlink() {
        let (sk, verifier) = test_signing_key(0x33);
        let mut catalog = sample_catalog(5);
        sign_catalog(&mut catalog, &sk);

        assert_eq!(
            clamp_signed_mirrors_cache_ttl_secs(0),
            MIN_SIGNED_MIRRORS_CACHE_TTL_SECS
        );
        assert_eq!(
            clamp_signed_mirrors_cache_ttl_secs(u64::MAX),
            MAX_SIGNED_MIRRORS_CACHE_TTL_SECS
        );
        assert_eq!(
            clamp_signed_mirrors_cache_ttl(Duration::from_secs(u64::MAX)),
            Duration::from_secs(MAX_SIGNED_MIRRORS_CACHE_TTL_SECS)
        );

        let entry = SignedMirrorCatalogCacheEntry::new(catalog, 1_700_000_000, u64::MAX);
        assert_eq!(entry.ttl_secs, MAX_SIGNED_MIRRORS_CACHE_TTL_SECS);
        assert!(entry.is_fresh_at(1_700_000_000));
        assert!(entry.is_fresh_at(1_700_000_000 + MAX_SIGNED_MIRRORS_CACHE_TTL_SECS - 1));
        assert!(!entry.is_fresh_at(1_700_000_000 + MAX_SIGNED_MIRRORS_CACHE_TTL_SECS));
        assert!(!entry.is_fresh_at(1_699_999_999));

        let dir = unique_temp_dir("cache-roundtrip");
        let cache_path = dir.join("mirrors.cache.json");
        entry.save_to_path(&cache_path, &verifier).unwrap();
        let loaded = SignedMirrorCatalogCacheEntry::load_from_path(&cache_path, &verifier).unwrap();
        assert_eq!(loaded, entry);

        let mut bad_ttl = entry.clone();
        bad_ttl.ttl_secs = MAX_SIGNED_MIRRORS_CACHE_TTL_SECS + 1;
        let bad_ttl_bytes = serde_json::to_vec(&bad_ttl).unwrap();
        let err = SignedMirrorCatalogCacheEntry::parse_and_verify(&bad_ttl_bytes, &verifier)
            .expect_err("cache TTL above hard cap must be rejected");
        assert!(err.to_string().contains("ttl_secs"));

        let mut zero_ttl = entry.clone();
        zero_ttl.ttl_secs = 0;
        let zero_ttl_bytes = serde_json::to_vec(&zero_ttl).unwrap();
        assert!(
            SignedMirrorCatalogCacheEntry::parse_and_verify(&zero_ttl_bytes, &verifier).is_err()
        );

        #[cfg(unix)]
        {
            let link_path = dir.join("mirrors.link.json");
            std::os::unix::fs::symlink(&cache_path, &link_path).unwrap();
            assert!(SignedMirrorCatalogCacheEntry::load_from_path(&link_path, &verifier).is_err());
            assert!(entry.save_to_path(&link_path, &verifier).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
