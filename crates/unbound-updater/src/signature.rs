//! Built-in Ed25519 update manifest signature verifier.
//!
//! Provides a zero-boilerplate [`Ed25519ManifestVerifier`] backed by pure-Rust
//! `ed25519-dalek`, with strict 32-byte key validation, RFC 8032 all-zero test
//! seed rejection, and optional compile-time key binding via
//! [`ENV_RELEASE_ED25519_PUBLIC_KEY_HEX`].

use ed25519_dalek::{Signature, VerifyingKey};
use unbound_updater_core::{ManifestSignatureVerifier, UpdateError, UpdateResult};

/// Default compile-time environment variable storing the 64-character hex
/// Ed25519 release public key injected by CI release pipelines.
pub const ENV_RELEASE_ED25519_PUBLIC_KEY_HEX: &str = "UNBOUND_RELEASE_ED25519_PUBLIC_KEY_HEX";

/// RFC 8032 test public key derived from the all-zero 32-byte seed (`[0u8; 32]`).
///
/// Unconditionally rejected so placeholder or test seeds can never be trusted
/// in production builds.
pub const RFC8032_ALL_ZERO_SEED_PUBLIC_KEY: [u8; 32] = [
    0x3b, 0x6a, 0x27, 0xbc, 0xce, 0xb6, 0xa4, 0x2d, 0x62, 0xa3, 0xa8, 0xd0, 0x2a, 0x6f, 0x0d, 0x73,
    0x65, 0x32, 0x15, 0x77, 0x1d, 0xe2, 0x43, 0xa6, 0x3a, 0xc0, 0x48, 0xa1, 0x8b, 0x59, 0xda, 0x29,
];

/// Built-in Ed25519 update manifest signature verifier.
///
/// Implements [`ManifestSignatureVerifier`] using strict Ed25519 verification
/// (`verify_strict`) against canonical manifest bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ed25519ManifestVerifier {
    verifying_key: VerifyingKey,
}

impl Ed25519ManifestVerifier {
    /// Constructs a verifier from a raw 32-byte Ed25519 public key.
    ///
    /// Returns `None` if the key matches [`RFC8032_ALL_ZERO_SEED_PUBLIC_KEY`] or
    /// is not a valid Ed25519 verifying key point.
    #[must_use]
    pub fn from_public_key_bytes(public_key: [u8; 32]) -> Option<Self> {
        if public_key == RFC8032_ALL_ZERO_SEED_PUBLIC_KEY {
            return None;
        }
        let verifying_key = VerifyingKey::from_bytes(&public_key).ok()?;
        Some(Self { verifying_key })
    }

    /// Parses an optional hex-encoded 32-byte Ed25519 public key string.
    ///
    /// Rejects `None`, empty/whitespace strings, invalid hex, non-32-byte keys,
    /// invalid curve points, and [`RFC8032_ALL_ZERO_SEED_PUBLIC_KEY`].
    #[must_use]
    pub fn from_public_key_hex(raw_hex: Option<&str>) -> Option<Self> {
        let trimmed = raw_hex?.trim();
        if trimmed.is_empty() {
            return None;
        }
        let bytes = decode_hex_array::<32>(trimmed)?;
        Self::from_public_key_bytes(bytes)
    }

    /// 从编译期环境变量 [`ENV_RELEASE_ED25519_PUBLIC_KEY_HEX`] 解析发布验签公钥。
    ///
    /// - 在 `#[cfg(not(debug_assertions))]` 发布构建中：缺钥、空白、格式非法或命中
    ///   [`RFC8032_ALL_ZERO_SEED_PUBLIC_KEY`] 时默认 Fail-Closed 返回 `Err(UpdateError::Signature(_))`；
    /// - 在 `#[cfg(debug_assertions)]` 开发构建中：缺钥或非法时返回 `Ok(None)`，便于无签名本地调试。
    ///
    /// 如需在发布构建中显式豁免无签名模式，请调用
    /// [`Self::from_configured_release_key_with_policy`]。
    pub fn from_configured_release_key() -> UpdateResult<Option<Self>> {
        Self::from_configured_release_key_with_policy(false)
    }

    /// 按显式无签名豁免开关解析编译期发布公钥。
    ///
    /// 当 `allow_unsigned == true` 且公钥缺失时返回 `Ok(None)`；
    /// 若提供了非空公钥但格式非法或为禁用测试钥，无论是否豁免均 Fail-Closed 返回错误。
    pub fn from_configured_release_key_with_policy(
        allow_unsigned: bool,
    ) -> UpdateResult<Option<Self>> {
        resolve_configured_release_key_with_policy(
            option_env!("UNBOUND_RELEASE_ED25519_PUBLIC_KEY_HEX"),
            !cfg!(debug_assertions),
            allow_unsigned,
        )
    }

    /// Returns the raw 32-byte public key bytes.
    #[must_use]
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.verifying_key.to_bytes()
    }

    /// Returns the lowercase 64-character hex representation of the public key.
    #[must_use]
    pub fn public_key_hex(&self) -> String {
        encode_hex_lower(&self.verifying_key.to_bytes())
    }
}

/// 按构建模式解析发布验签公钥（`is_release_build == true` 时缺钥或非法公钥一律 Fail-Closed）。
pub fn resolve_configured_release_key(
    raw_hex: Option<&str>,
    is_release_build: bool,
) -> UpdateResult<Option<Ed25519ManifestVerifier>> {
    resolve_configured_release_key_with_policy(raw_hex, is_release_build, false)
}

/// 按构建模式与显式无签名豁免开关解析发布验签公钥。
///
/// 规则：
/// - 若提供非空公钥但格式非法或命中 [`RFC8032_ALL_ZERO_SEED_PUBLIC_KEY`]：
///   在发布构建中（以及未豁免场景）一律返回 `Err(UpdateError::Signature(_))`；
/// - 若公钥缺失或全空白：
///   - `allow_unsigned == true` 或 `!is_release_build` 时返回 `Ok(None)`；
///   - `is_release_build && !allow_unsigned` 时 Fail-Closed 返回 `Err(UpdateError::Signature(_))`。
pub fn resolve_configured_release_key_with_policy(
    raw_hex: Option<&str>,
    is_release_build: bool,
    allow_unsigned: bool,
) -> UpdateResult<Option<Ed25519ManifestVerifier>> {
    let normalized = raw_hex.map(str::trim).filter(|s| !s.is_empty());
    let Some(hex_str) = normalized else {
        if is_release_build && !allow_unsigned {
            return Err(UpdateError::Signature(format!(
                "release build requires {ENV_RELEASE_ED25519_PUBLIC_KEY_HEX} to be configured"
            )));
        }
        return Ok(None);
    };

    if let Some(verifier) = Ed25519ManifestVerifier::from_public_key_hex(Some(hex_str)) {
        return Ok(Some(verifier));
    }

    if is_release_build {
        return Err(UpdateError::Signature(format!(
            "configured {ENV_RELEASE_ED25519_PUBLIC_KEY_HEX} is invalid or uses a forbidden test key"
        )));
    }
    Ok(None)
}

impl ManifestSignatureVerifier for Ed25519ManifestVerifier {
    fn verify(&self, canonical_payload: &[u8], signature_hex: &str) -> UpdateResult<()> {
        let trimmed = signature_hex.trim();
        let sig_bytes = decode_hex_array::<64>(trimmed).ok_or_else(|| {
            UpdateError::Signature(String::from(
                "Ed25519 signature must be a valid 128-character hex string",
            ))
        })?;
        let signature = Signature::from_bytes(&sig_bytes);
        self.verifying_key
            .verify_strict(canonical_payload, &signature)
            .map_err(|_| {
                UpdateError::Signature(String::from(
                    "update manifest Ed25519 signature verification failed",
                ))
            })
    }
}

/// Decodes a hex string of exact length `2 * N` into a fixed-size byte array.
fn decode_hex_array<const N: usize>(hex_str: &str) -> Option<[u8; N]> {
    let raw = hex_str.as_bytes();
    if raw.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (idx, chunk) in raw.as_chunks::<2>().0.iter().enumerate() {
        let hi = decode_hex_nibble(chunk[0])?;
        let lo = decode_hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Some(out)
}

const fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Encodes bytes as lowercase hexadecimal.
pub(crate) fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};
    use unbound_updater_core::{ManifestFile, UpdateManifest};

    use super::*;

    const TEST_RFC8032_ALL_ZERO_SEED_PUBLIC_KEY_HEX: &str =
        "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";

    fn sample_manifest(signature_ed25519_hex: Option<String>) -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            version: String::from("0.2.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x86_64"),
            published_at: String::from("2026-12-13T00:00:00Z"),
            full_package: None,
            components: Vec::new(),
            files: vec![ManifestFile {
                path: String::from("app"),
                sha256: "a".repeat(64),
                size: 1024,
                executable: true,
                component: String::from("app"),
                archive_url: String::from("https://example.invalid/app.pjlz"),
                archive_sha256: "b".repeat(64),
                archive_size: 512,
                compression: String::from("lz"),
            }],
            deltas: Vec::new(),
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex,
        }
    }

    #[test]
    fn from_public_key_hex_rejects_empty_and_whitespace() {
        assert!(Ed25519ManifestVerifier::from_public_key_hex(None).is_none());
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some("")).is_none());
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some("   \t\r\n  ")).is_none());
    }

    #[test]
    fn from_public_key_hex_rejects_invalid_hex_and_wrong_length() {
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some("zzzz")).is_none());
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some("abc")).is_none());
        let hex_31 = "11".repeat(31);
        let hex_33 = "11".repeat(33);
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some(&hex_31)).is_none());
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some(&hex_33)).is_none());
    }

    #[test]
    fn from_public_key_hex_rejects_rfc8032_all_zero_seed_public_key() {
        let zero_seed_key = SigningKey::from_bytes(&[0u8; 32]).verifying_key();
        assert_eq!(zero_seed_key.to_bytes(), RFC8032_ALL_ZERO_SEED_PUBLIC_KEY);
        assert!(
            Ed25519ManifestVerifier::from_public_key_bytes(RFC8032_ALL_ZERO_SEED_PUBLIC_KEY)
                .is_none()
        );
        assert!(
            Ed25519ManifestVerifier::from_public_key_hex(Some(
                TEST_RFC8032_ALL_ZERO_SEED_PUBLIC_KEY_HEX
            ))
            .is_none()
        );
        let upper = TEST_RFC8032_ALL_ZERO_SEED_PUBLIC_KEY_HEX.to_ascii_uppercase();
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some(&upper)).is_none());
        let padded = format!("  {TEST_RFC8032_ALL_ZERO_SEED_PUBLIC_KEY_HEX}\n");
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some(&padded)).is_none());
    }

    #[test]
    fn verifies_rfc8032_official_test_vector_2() {
        // RFC 8032 Section 7.1 TEST 2 (1-byte message 0x72)
        let pub_hex = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
        let sig_hex = "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00";
        let verifier = Ed25519ManifestVerifier::from_public_key_hex(Some(pub_hex))
            .expect("RFC 8032 test vector 2 public key must be accepted");
        assert_eq!(verifier.public_key_hex(), pub_hex);
        assert!(verifier.verify(&[0x72], sig_hex).is_ok());
        assert!(matches!(
            verifier.verify(&[0x73], sig_hex),
            Err(UpdateError::Signature(_))
        ));
    }

    #[test]
    fn signs_and_verifies_canonical_manifest_and_rejects_tampering() {
        let signing_key = SigningKey::from_bytes(&[0x42u8; 32]);
        let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
        let verifier = Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex))
            .expect("valid non-zero key should construct verifier");

        let mut manifest = sample_manifest(None);
        // Unsigned manifest must be rejected when verifier is configured
        assert!(matches!(
            manifest.verify_signature(&verifier),
            Err(UpdateError::Signature(_))
        ));

        let payload = manifest.canonical_signing_bytes();
        let sig_hex = encode_hex_lower(&signing_key.sign(&payload).to_bytes());
        manifest.signature_ed25519_hex = Some(sig_hex.clone());
        assert!(manifest.verify_signature(&verifier).is_ok());

        // Round-trip through JSON and verify
        let reparsed = UpdateManifest::from_json(&manifest.to_json_pretty()).expect("reparse");
        assert!(reparsed.verify_signature(&verifier).is_ok());

        // Tampered manifest content must be rejected
        let mut tampered_manifest = reparsed.clone();
        tampered_manifest.version = String::from("0.2.1");
        assert!(matches!(
            tampered_manifest.verify_signature(&verifier),
            Err(UpdateError::Signature(_))
        ));

        // Tampered signature must be rejected
        let mut tampered_sig = reparsed;
        let flipped = if let Some(rest) = sig_hex.strip_prefix('0') {
            format!("1{rest}")
        } else {
            format!("0{}", &sig_hex[1..])
        };
        tampered_sig.signature_ed25519_hex = Some(flipped);
        assert!(matches!(
            tampered_sig.verify_signature(&verifier),
            Err(UpdateError::Signature(_))
        ));

        // Malformed hex signature must be rejected
        assert!(matches!(
            verifier.verify(&payload, "not-valid-hex"),
            Err(UpdateError::Signature(_))
        ));
    }

    #[test]
    fn from_configured_release_key_follows_build_mode_when_unset() {
        if option_env!("UNBOUND_RELEASE_ED25519_PUBLIC_KEY_HEX").is_none() {
            let result = Ed25519ManifestVerifier::from_configured_release_key();
            if cfg!(debug_assertions) {
                assert!(result.expect("debug allows missing key").is_none());
            } else {
                assert!(matches!(result, Err(UpdateError::Signature(_))));
            }
            assert!(
                Ed25519ManifestVerifier::from_configured_release_key_with_policy(true)
                    .expect("explicit unsigned override")
                    .is_none()
            );
        }
    }

    #[test]
    fn resolve_configured_release_key_fails_closed_in_release_mode() {
        // 发布构建缺钥 / 空白 / 非法格式 / 禁用全零测试钥 -> 一律 Fail-Closed
        assert!(matches!(
            resolve_configured_release_key(None, true),
            Err(UpdateError::Signature(_))
        ));
        assert!(matches!(
            resolve_configured_release_key(Some("   "), true),
            Err(UpdateError::Signature(_))
        ));
        assert!(matches!(
            resolve_configured_release_key(Some("not-hex"), true),
            Err(UpdateError::Signature(_))
        ));
        assert!(matches!(
            resolve_configured_release_key(Some(TEST_RFC8032_ALL_ZERO_SEED_PUBLIC_KEY_HEX), true),
            Err(UpdateError::Signature(_))
        ));

        // 显式无签名豁免仅放行缺钥，不放行非法公钥或禁用测试钥
        assert!(
            resolve_configured_release_key_with_policy(None, true, true)
                .expect("explicit allow_unsigned permits missing key")
                .is_none()
        );
        assert!(matches!(
            resolve_configured_release_key_with_policy(
                Some(TEST_RFC8032_ALL_ZERO_SEED_PUBLIC_KEY_HEX),
                true,
                true
            ),
            Err(UpdateError::Signature(_))
        ));

        // 合法公钥在发布与开发构建中均返回 verifier
        let valid_pub_hex = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
        let resolved = resolve_configured_release_key(Some(valid_pub_hex), true)
            .expect("valid release key")
            .expect("verifier present");
        assert_eq!(resolved.public_key_hex(), valid_pub_hex);

        // 开发构建缺钥允许返回 Ok(None)
        assert!(
            resolve_configured_release_key(None, false)
                .expect("debug permits missing key")
                .is_none()
        );
    }
}
