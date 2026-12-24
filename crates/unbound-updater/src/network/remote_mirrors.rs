//! Ed25519 签名校验的远程内置镜像节点目录（`mirrors.json`）。
//!
//! 严格坚持 Fail-Closed 安全原则：
//! 1. 必须由受信任的 [`ManifestSignatureVerifier`]（生产环境为 [`crate::signature::Ed25519ManifestVerifier`]）
//!    验证通过后方可生效，绝不信任未签名或验签失败的远程镜像列表；
//! 2. 强制校验 `schema_version`、严格单调递增 `revision`（防回滚）、体积、镜像节点数、字段长度与缓存 TTL 硬上限；
//! 3. 远程目录仅允许下发以 [`BUILTIN_GITHUB_MIRROR_ID_PREFIX`] 开头的内置 GitHub 镜像规则，
//!    目标地址必须为无嵌密凭据的 `https://`，匹配域名必须位于 GitHub 白名单集合内，绝不允许劫持非 GitHub 域名
//!    或覆盖用户自定义镜像规则。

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

/// 签名远程镜像目录当前 Schema 版本号。
pub const SIGNED_MIRRORS_SCHEMA_VERSION: u32 = 1;
/// 签名远程镜像目录最大允许体积（256 KiB，防止异常超大载荷耗尽内存）。
pub const MAX_SIGNED_MIRRORS_BYTES: usize = 256 * 1024;
/// 本地签名镜像目录缓存信封最大允许体积（260 KiB，含时间戳与 TTL 元数据）。
pub const MAX_SIGNED_MIRRORS_CACHE_BYTES: usize = MAX_SIGNED_MIRRORS_BYTES + 4 * 1024;
/// 签名远程镜像目录最大允许镜像节点条目数。
pub const MAX_SIGNED_MIRROR_RULES: usize = 32;
/// 单条远程镜像规则允许的最大匹配域名条目数。
pub const MAX_SIGNED_MIRROR_MATCH_PATTERNS: usize = 16;
/// 远程镜像规则 ID 允许的最大字节长度。
pub const MAX_SIGNED_MIRROR_ID_LEN: usize = 128;
/// 远程镜像规则名称允许的最大字节长度。
pub const MAX_SIGNED_MIRROR_NAME_LEN: usize = 256;
/// 远程镜像规则目标地址/模板允许的最大字节长度。
pub const MAX_SIGNED_MIRROR_TARGET_LEN: usize = 2048;
/// 远程镜像规则单条匹配主机名允许的最大字节长度。
pub const MAX_SIGNED_MIRROR_PATTERN_LEN: usize = 128;
/// 签名目录 `published_at` 字段允许的最大字节长度。
pub const MAX_SIGNED_MIRROR_PUBLISHED_AT_LEN: usize = 64;
/// Ed25519 签名十六进制字符串固定长度（64 字节 = 128 位十六进制字符）。
pub const SIGNED_MIRROR_SIGNATURE_HEX_LEN: usize = 128;
/// 本地签名镜像目录缓存默认 TTL（6 小时，单位：秒）。
pub const DEFAULT_SIGNED_MIRRORS_CACHE_TTL_SECS: u64 = 6 * 3600;
/// 本地签名镜像目录缓存最小允许 TTL（60 秒）。
pub const MIN_SIGNED_MIRRORS_CACHE_TTL_SECS: u64 = 60;
/// 本地签名镜像目录缓存最大允许 TTL（7 天，单位：秒）。
pub const MAX_SIGNED_MIRRORS_CACHE_TTL_SECS: u64 = 7 * 24 * 3600;
/// 签名域分隔前缀，防止跨协议签名重放攻击。
const SIGNED_MIRRORS_DOMAIN_PREFIX: &[u8] = b"unbound-mirror-catalog-v1\n";

/// 将远程签名镜像目录缓存 TTL（秒）钳制在安全硬边界 `60s..=7d` 内。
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

/// 将远程签名镜像目录缓存 TTL 钳制在安全硬边界 `60s..=7d` 内。
#[must_use]
pub const fn clamp_signed_mirrors_cache_ttl(ttl: Duration) -> Duration {
    Duration::from_secs(clamp_signed_mirrors_cache_ttl_secs(ttl.as_secs()))
}

/// 经 Ed25519 签名的远程内置镜像目录文档（`mirrors.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedMirrorCatalog {
    /// 目录 Schema 版本号（当前仅接受 [`SIGNED_MIRRORS_SCHEMA_VERSION`]）。
    pub schema_version: u32,
    /// 单调递增修订号（必须 `>= 1`，应用时必须严格大于本地已应用的 `remote_mirrors_revision`）。
    pub revision: u64,
    /// 发布时间（ISO-8601 字符串，例如 `"2026-12-13T12:00:00Z"`）。
    pub published_at: String,
    /// 内置 GitHub 镜像规则列表（按建议优先级排列）。
    pub mirrors: Vec<UrlMirrorRule>,
    /// 64 字节（128 位十六进制）Ed25519 签名，覆盖 [`Self::canonical_signing_bytes`]。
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
    /// 生成用于 Ed25519 签名与验签的规范化字节载荷（含域分隔前缀，不含 `signature_ed25519`）。
    ///
    /// 直接写入带前缀的目标缓冲区，消除先序列化至临时 `Vec<u8>` 再整体拷贝的热路径开销。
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

    /// 从任意字节流（例如 HTTP 响应体或本地文件句柄）执行有界读取、解析并严格验签（Fail-Closed）。
    pub fn parse_and_verify_reader<R: Read>(
        reader: R,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        let mut buf = Vec::new();
        let limit = (MAX_SIGNED_MIRRORS_BYTES as u64).saturating_add(1);
        reader.take(limit).read_to_end(&mut buf)?;
        Self::parse_and_verify(&buf, verifier)
    }

    /// 从本地路径执行不跟随符号链接的有界读取、解析并严格验签（Fail-Closed）。
    pub fn load_from_path_verified(
        path: &Path,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        let (bytes, _, _) = read_file_bounded_no_symlink(path, MAX_SIGNED_MIRRORS_BYTES)?;
        Self::parse_and_verify(&bytes, verifier)
    }

    /// 解析并严格校验远程签名镜像目录字节流（Fail-Closed）。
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

    /// 对已解析的目录执行廉价边界预检、Ed25519 密码学验签与全部安全不变量校验。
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

        // 在构造规范化验签字节流前先做廉价字段长度与控制字符边界检查，防止超大字段触发内存放大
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

        // 执行密码学验签，杜绝任何未通过签名的条目进入后续语义策略逻辑
        let canonical = self.canonical_signing_bytes()?;
        verifier.verify(&canonical, signature).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "signed mirror catalog Ed25519 signature verification failed: {err}"
            ))
        })?;

        // 严格校验每一条内置镜像规则的安全边界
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

/// 持久化于本地磁盘的签名远程镜像目录缓存信封（带硬 TTL 上限与强制重验签）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedMirrorCatalogCacheEntry {
    /// 拉取并写入缓存时的 Unix 时间戳（秒）。
    pub fetched_at_unix_secs: u64,
    /// 缓存有效期（秒，严格约束于 `MIN_SIGNED_MIRRORS_CACHE_TTL_SECS..=MAX_SIGNED_MIRRORS_CACHE_TTL_SECS`）。
    pub ttl_secs: u64,
    /// 经 Ed25519 签名的远程镜像目录主体。
    pub catalog: SignedMirrorCatalog,
}

impl SignedMirrorCatalogCacheEntry {
    /// 构造缓存信封并将 `ttl_secs` 自动钳制在安全硬边界内。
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

    /// 返回经硬边界钳制后的有效 TTL（秒）。
    #[must_use]
    pub const fn effective_ttl_secs(&self) -> u64 {
        clamp_signed_mirrors_cache_ttl_secs(self.ttl_secs)
    }

    /// 判断缓存在指定 Unix 时间戳（秒）处是否仍然新鲜。
    ///
    /// 若 `now_unix_secs < fetched_at_unix_secs`（例如时钟回拨或恶意篡改未来时间戳），
    /// 按 Fail-Closed 原则直接判定为失效（`false`）。
    #[must_use]
    pub const fn is_fresh_at(&self, now_unix_secs: u64) -> bool {
        if now_unix_secs < self.fetched_at_unix_secs {
            return false;
        }
        now_unix_secs - self.fetched_at_unix_secs < self.effective_ttl_secs()
    }

    /// 解析并严格校验本地缓存信封字节流（校验体积、TTL 硬边界并重新执行 Ed25519 验签）。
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

    /// 从本地缓存路径执行不跟随符号链接的有界读取与强制验签。
    pub fn load_from_path(
        path: &Path,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<Self> {
        let (bytes, _, _) = read_file_bounded_no_symlink(path, MAX_SIGNED_MIRRORS_CACHE_BYTES)?;
        Self::parse_and_verify(&bytes, verifier)
    }

    /// 校验 TTL 与 Ed25519 签名后，以拒绝符号链接的原子替换方式持久化至本地缓存路径。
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

        // 1. 超过最大镜像规则数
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

        // 2. published_at 超长或含控制字符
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

        // 3. 签名格式非 128 位十六进制直接快速失败
        let mut bad_sig = sample_catalog(1);
        bad_sig.signature_ed25519 = "zzzz".to_string();
        let err = SignedMirrorCatalog::parse_and_verify(
            &serde_json::to_vec(&bad_sig).unwrap(),
            &verifier,
        )
        .expect_err("malformed hex signature must fail fast");
        assert!(err.to_string().contains("128 hex"));

        // 4. 规则 target 过长或包含内嵌凭据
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

        // 5. match_patterns 超过条目上限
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
        // 时钟回拨或未来时间戳必须 Fail-Closed 返回 false
        assert!(!entry.is_fresh_at(1_699_999_999));

        let dir = unique_temp_dir("cache-roundtrip");
        let cache_path = dir.join("mirrors.cache.json");
        entry.save_to_path(&cache_path, &verifier).unwrap();
        let loaded = SignedMirrorCatalogCacheEntry::load_from_path(&cache_path, &verifier).unwrap();
        assert_eq!(loaded, entry);

        // 超出硬上限的 ttl_secs 在解析本地缓存时必须被拒绝
        let mut bad_ttl = entry.clone();
        bad_ttl.ttl_secs = MAX_SIGNED_MIRRORS_CACHE_TTL_SECS + 1;
        let bad_ttl_bytes = serde_json::to_vec(&bad_ttl).unwrap();
        let err = SignedMirrorCatalogCacheEntry::parse_and_verify(&bad_ttl_bytes, &verifier)
            .expect_err("cache TTL above hard cap must be rejected");
        assert!(err.to_string().contains("ttl_secs"));

        // 零 TTL 同样必须被拒绝
        let mut zero_ttl = entry.clone();
        zero_ttl.ttl_secs = 0;
        let zero_ttl_bytes = serde_json::to_vec(&zero_ttl).unwrap();
        assert!(
            SignedMirrorCatalogCacheEntry::parse_and_verify(&zero_ttl_bytes, &verifier).is_err()
        );

        // 符号链接目标必须被 load_from_path 与 save_to_path 拒绝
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
