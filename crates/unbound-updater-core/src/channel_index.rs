use std::collections::BTreeMap;

use crate::error::{UpdateError, UpdateResult};
use crate::json::{JsonValue, parse_json};
use crate::manifest::ManifestSignatureVerifier;
use crate::version::{ReleaseChannel, SemVer};

pub const CHANNEL_INDEX_SCHEMA_VERSION: u32 = 1;

pub const CHANNEL_INDEX_FILENAME: &str = "update-channels.json";

pub const MAX_CHANNEL_INDEX_JSON_BYTES: usize = 2 * 1024 * 1024;

pub const MAX_CHANNEL_INDEX_CHANNELS: usize = 2;

pub const MAX_PLATFORMS_PER_CHANNEL: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelPlatformAsset {
    pub platform: String,
    pub manifest_url: String,
    pub manifest_sha256: Option<String>,
    pub manifest_size: Option<u64>,
    pub asset_base_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelEntry {
    pub channel: ReleaseChannel,
    pub tag: String,
    pub version: String,
    pub prerelease: bool,
    pub published_at: Option<String>,
    pub release_url: Option<String>,
    pub assets: BTreeMap<String, ChannelPlatformAsset>,
}

impl ChannelEntry {
    pub fn semver(&self) -> UpdateResult<SemVer> {
        SemVer::parse(&self.version)
    }

    #[must_use]
    pub fn find_platform_asset(&self, platform: &str) -> Option<&ChannelPlatformAsset> {
        self.assets.get(platform)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelIndex {
    pub schema_version: u32,
    pub repo: String,
    pub sequence: u64,
    pub generated_at: String,
    pub channels: BTreeMap<String, ChannelEntry>,
    pub signature_ed25519_hex: Option<String>,
}

impl ChannelIndex {
    #[must_use]
    pub fn to_json_pretty(&self) -> String {
        self.to_json_value(true).to_pretty_string()
    }

    #[must_use]
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        self.to_json_value(false).to_compact_string().into_bytes()
    }

    #[must_use]
    pub fn channel(&self, channel: ReleaseChannel) -> Option<&ChannelEntry> {
        self.channels.get(channel_key(channel))
    }

    #[must_use]
    pub fn stable(&self) -> Option<&ChannelEntry> {
        self.channel(ReleaseChannel::Stable)
    }

    #[must_use]
    pub fn preview(&self) -> Option<&ChannelEntry> {
        self.channel(ReleaseChannel::Preview)
    }

    pub fn from_json(raw: &str) -> UpdateResult<Self> {
        if raw.len() > MAX_CHANNEL_INDEX_JSON_BYTES {
            return Err(UpdateError::InvalidManifest(format!(
                "channel index JSON size {} exceeds maximum allowed {MAX_CHANNEL_INDEX_JSON_BYTES} bytes",
                raw.len()
            )));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "channel index JSON is empty",
            )));
        }
        if trimmed.starts_with('<') {
            return Err(UpdateError::InvalidManifest(String::from(
                "expected JSON object for channel index, got HTML/markup",
            )));
        }

        let root = parse_json(trimmed).map_err(UpdateError::InvalidManifest)?;
        let root_entries = root.into_object().map_err(UpdateError::InvalidManifest)?;

        let mut schema_u64: Option<u64> = None;
        let mut repo: Option<String> = None;
        let mut sequence: Option<u64> = None;
        let mut generated_at: Option<String> = None;
        let mut channels_val: Option<JsonValue> = None;
        let mut signature_ed25519_hex: Option<String> = None;

        for (field, val) in root_entries {
            match field.as_str() {
                "schema_version" => schema_u64 = Some(into_required_u64("schema_version", &val)?),
                "repo" => repo = Some(into_required_string("repo", val)?),
                "sequence" => sequence = Some(into_required_u64("sequence", &val)?),
                "generated_at" => generated_at = Some(into_required_string("generated_at", val)?),
                "channels" => channels_val = Some(val),
                "signature_ed25519_hex" => {
                    signature_ed25519_hex = into_optional_string("signature_ed25519_hex", val)?;
                }
                _ => {}
            }
        }

        let schema_u64 = schema_u64.ok_or_else(|| {
            UpdateError::InvalidManifest(String::from("missing field `schema_version`"))
        })?;
        let schema_version = u32::try_from(schema_u64)
            .map_err(|_| UpdateError::InvalidManifest(String::from("schema_version out of u32")))?;
        let repo =
            repo.ok_or_else(|| UpdateError::InvalidManifest(String::from("missing field `repo`")))?;
        let sequence = sequence.ok_or_else(|| {
            UpdateError::InvalidManifest(String::from("missing field `sequence`"))
        })?;
        let generated_at = generated_at.ok_or_else(|| {
            UpdateError::InvalidManifest(String::from("missing field `generated_at`"))
        })?;
        let channels_val = channels_val.ok_or_else(|| {
            UpdateError::InvalidManifest(String::from("missing field `channels`"))
        })?;
        let channels_entries = channels_val
            .into_object()
            .map_err(UpdateError::InvalidManifest)?;
        if channels_entries.len() > MAX_CHANNEL_INDEX_CHANNELS {
            return Err(UpdateError::InvalidManifest(format!(
                "channel index channel count {} exceeds maximum allowed {MAX_CHANNEL_INDEX_CHANNELS}",
                channels_entries.len()
            )));
        }

        let mut channels = BTreeMap::new();
        for (key, val) in channels_entries {
            let channel = parse_channel_key(&key)?;
            if channels.contains_key(&key) {
                return Err(UpdateError::InvalidManifest(format!(
                    "duplicate channel key `{key}` in channel index"
                )));
            }
            let entry = parse_channel_entry(&key, channel, val)?;
            channels.insert(key, entry);
        }

        let index = Self {
            schema_version,
            repo,
            sequence,
            generated_at,
            channels,
            signature_ed25519_hex,
        };
        index.validate()?;
        Ok(index)
    }

    pub fn validate(&self) -> UpdateResult<()> {
        if self.schema_version != CHANNEL_INDEX_SCHEMA_VERSION {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported channel index schema_version {}, expected {CHANNEL_INDEX_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        if self.repo.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "channel index repo must not be empty",
            )));
        }
        if self.generated_at.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "channel index generated_at must not be empty",
            )));
        }
        if self.channels.len() > MAX_CHANNEL_INDEX_CHANNELS {
            return Err(UpdateError::InvalidManifest(format!(
                "channel index channel count {} exceeds maximum allowed {MAX_CHANNEL_INDEX_CHANNELS}",
                self.channels.len()
            )));
        }

        for (key, entry) in &self.channels {
            let expected_channel = parse_channel_key(key)?;
            if entry.channel != expected_channel {
                return Err(UpdateError::InvalidManifest(format!(
                    "channel key `{key}` does not match entry channel {:?}",
                    entry.channel
                )));
            }
            if entry.tag.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "channel `{key}` tag must not be empty"
                )));
            }
            let semver = SemVer::parse(&entry.version)?;
            if expected_channel == ReleaseChannel::Stable
                && (entry.prerelease || semver.is_prerelease())
            {
                return Err(UpdateError::InvalidManifest(format!(
                    "stable channel entry `{}` must not be prerelease",
                    entry.tag
                )));
            }
            if entry.assets.len() > MAX_PLATFORMS_PER_CHANNEL {
                return Err(UpdateError::InvalidManifest(format!(
                    "channel `{key}` platform count {} exceeds maximum allowed {MAX_PLATFORMS_PER_CHANNEL}",
                    entry.assets.len()
                )));
            }

            for (platform_key, asset) in &entry.assets {
                if platform_key.trim().is_empty() || asset.platform.trim().is_empty() {
                    return Err(UpdateError::InvalidManifest(format!(
                        "channel `{key}` contains empty platform key"
                    )));
                }
                if platform_key != &asset.platform {
                    return Err(UpdateError::InvalidManifest(format!(
                        "channel `{key}` asset key `{platform_key}` does not match platform `{}`",
                        asset.platform
                    )));
                }
                if asset.manifest_url.trim().is_empty() {
                    return Err(UpdateError::InvalidManifest(format!(
                        "channel `{key}` platform `{platform_key}` manifest_url must not be empty"
                    )));
                }
                if let Some(sha) = &asset.manifest_sha256 {
                    validate_sha256_hex(key, platform_key, sha)?;
                }
            }
        }

        if let Some(sig) = &self.signature_ed25519_hex {
            let trimmed = sig.trim();
            if trimmed.len() != 128 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(UpdateError::Signature(String::from(
                    "signature_ed25519_hex must be a 128-character hex string",
                )));
            }
        }

        Ok(())
    }

    pub fn verify_signature(&self, verifier: &dyn ManifestSignatureVerifier) -> UpdateResult<()> {
        let Some(sig) = &self.signature_ed25519_hex else {
            return Err(UpdateError::Signature(String::from(
                "channel index does not contain signature_ed25519_hex",
            )));
        };
        let payload = self.canonical_signing_bytes();
        verifier.verify(&payload, sig)
    }

    fn to_json_value(&self, include_signature: bool) -> JsonValue {
        let mut root = vec![
            (
                String::from("schema_version"),
                JsonValue::Uint(u64::from(self.schema_version)),
            ),
            (String::from("repo"), JsonValue::String(self.repo.clone())),
            (String::from("sequence"), JsonValue::Uint(self.sequence)),
            (
                String::from("generated_at"),
                JsonValue::String(self.generated_at.clone()),
            ),
        ];

        let mut channel_entries = Vec::with_capacity(self.channels.len());
        for (key, entry) in &self.channels {
            let mut ch_obj = vec![
                (String::from("tag"), JsonValue::String(entry.tag.clone())),
                (
                    String::from("version"),
                    JsonValue::String(entry.version.clone()),
                ),
                (
                    String::from("prerelease"),
                    JsonValue::Bool(entry.prerelease),
                ),
            ];
            if let Some(published_at) = &entry.published_at {
                ch_obj.push((
                    String::from("published_at"),
                    JsonValue::String(published_at.clone()),
                ));
            }
            if let Some(release_url) = &entry.release_url {
                ch_obj.push((
                    String::from("release_url"),
                    JsonValue::String(release_url.clone()),
                ));
            }

            let mut asset_entries = Vec::with_capacity(entry.assets.len());
            for (platform_key, asset) in &entry.assets {
                let mut asset_obj = vec![(
                    String::from("manifest_url"),
                    JsonValue::String(asset.manifest_url.clone()),
                )];
                if let Some(sha) = &asset.manifest_sha256 {
                    asset_obj.push((
                        String::from("manifest_sha256"),
                        JsonValue::String(sha.to_ascii_lowercase()),
                    ));
                }
                if let Some(size) = asset.manifest_size {
                    asset_obj.push((String::from("manifest_size"), JsonValue::Uint(size)));
                }
                if let Some(base_url) = &asset.asset_base_url {
                    asset_obj.push((
                        String::from("asset_base_url"),
                        JsonValue::String(base_url.clone()),
                    ));
                }
                asset_entries.push((platform_key.clone(), JsonValue::Object(asset_obj)));
            }
            ch_obj.push((String::from("assets"), JsonValue::Object(asset_entries)));
            channel_entries.push((key.clone(), JsonValue::Object(ch_obj)));
        }

        root.push((String::from("channels"), JsonValue::Object(channel_entries)));

        if include_signature && let Some(sig) = &self.signature_ed25519_hex {
            root.push((
                String::from("signature_ed25519_hex"),
                JsonValue::String(sig.to_ascii_lowercase()),
            ));
        }

        JsonValue::Object(root)
    }
}

pub fn parse_and_verify_channel_index(
    raw: &str,
    verifier: &dyn ManifestSignatureVerifier,
) -> UpdateResult<ChannelIndex> {
    let index = ChannelIndex::from_json(raw)?;
    index.verify_signature(verifier)?;
    Ok(index)
}

fn parse_channel_entry(
    key: &str,
    channel: ReleaseChannel,
    val: JsonValue,
) -> UpdateResult<ChannelEntry> {
    let entries = val.into_object().map_err(UpdateError::InvalidManifest)?;
    let mut tag: Option<String> = None;
    let mut version: Option<String> = None;
    let mut prerelease = false;
    let mut published_at: Option<String> = None;
    let mut release_url: Option<String> = None;
    let mut assets_val: Option<JsonValue> = None;

    for (field, field_val) in entries {
        match field.as_str() {
            "tag" => tag = Some(into_required_string("tag", field_val)?),
            "version" => version = Some(into_required_string("version", field_val)?),
            "prerelease" => {
                prerelease = into_optional_bool("prerelease", &field_val)?.unwrap_or(false);
            }
            "published_at" => published_at = into_optional_string("published_at", field_val)?,
            "release_url" => release_url = into_optional_string("release_url", field_val)?,
            "assets" => assets_val = Some(field_val),
            _ => {}
        }
    }

    let tag =
        tag.ok_or_else(|| UpdateError::InvalidManifest(String::from("missing field `tag`")))?;
    let version = version
        .ok_or_else(|| UpdateError::InvalidManifest(String::from("missing field `version`")))?;
    let assets_val = assets_val.ok_or_else(|| {
        UpdateError::InvalidManifest(format!("missing field `channels.{key}.assets`"))
    })?;
    let assets_entries = assets_val
        .into_object()
        .map_err(UpdateError::InvalidManifest)?;
    if assets_entries.len() > MAX_PLATFORMS_PER_CHANNEL {
        return Err(UpdateError::InvalidManifest(format!(
            "channel `{key}` platform count {} exceeds maximum allowed {MAX_PLATFORMS_PER_CHANNEL}",
            assets_entries.len()
        )));
    }

    let mut assets = BTreeMap::new();
    for (platform_key, asset_val) in assets_entries {
        if assets.contains_key(&platform_key) {
            return Err(UpdateError::InvalidManifest(format!(
                "duplicate platform key `{platform_key}` in channel `{key}`"
            )));
        }
        let asset = parse_channel_platform_asset(key, &platform_key, asset_val)?;
        assets.insert(platform_key, asset);
    }

    Ok(ChannelEntry {
        channel,
        tag,
        version,
        prerelease,
        published_at,
        release_url,
        assets,
    })
}

fn parse_channel_platform_asset(
    channel_key: &str,
    platform_key: &str,
    asset_val: JsonValue,
) -> UpdateResult<ChannelPlatformAsset> {
    let entries = asset_val
        .into_object()
        .map_err(UpdateError::InvalidManifest)?;
    let mut platform: Option<String> = None;
    let mut manifest_url: Option<String> = None;
    let mut manifest_sha256: Option<String> = None;
    let mut manifest_size: Option<u64> = None;
    let mut asset_base_url: Option<String> = None;

    for (field, field_val) in entries {
        match field.as_str() {
            "platform" => platform = into_optional_string("platform", field_val)?,
            "manifest_url" => {
                manifest_url = Some(into_required_string("manifest_url", field_val)?);
            }
            "manifest_sha256" => {
                manifest_sha256 = into_optional_string("manifest_sha256", field_val)?;
            }
            "manifest_size" => manifest_size = into_optional_u64("manifest_size", &field_val)?,
            "asset_base_url" => {
                asset_base_url = into_optional_string("asset_base_url", field_val)?;
            }
            _ => {}
        }
    }

    let platform = platform.unwrap_or_else(|| platform_key.to_owned());
    if platform != platform_key {
        return Err(UpdateError::InvalidManifest(format!(
            "channel `{channel_key}` asset key `{platform_key}` does not match platform `{platform}`"
        )));
    }
    let manifest_url = manifest_url.ok_or_else(|| {
        UpdateError::InvalidManifest(String::from("missing field `manifest_url`"))
    })?;

    Ok(ChannelPlatformAsset {
        platform,
        manifest_url,
        manifest_sha256,
        manifest_size,
        asset_base_url,
    })
}

fn channel_key(channel: ReleaseChannel) -> &'static str {
    match channel {
        ReleaseChannel::Stable => "stable",
        ReleaseChannel::Preview => "preview",
    }
}

fn parse_channel_key(key: &str) -> UpdateResult<ReleaseChannel> {
    match key {
        "stable" => Ok(ReleaseChannel::Stable),
        "preview" => Ok(ReleaseChannel::Preview),
        other => Err(UpdateError::InvalidManifest(format!(
            "unsupported channel key `{other}`, expected `stable` or `preview`"
        ))),
    }
}

fn validate_sha256_hex(channel_key: &str, platform_key: &str, raw: &str) -> UpdateResult<()> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(UpdateError::InvalidManifest(format!(
            "invalid SHA-256 hex digest for `channels.{channel_key}.assets.{platform_key}`"
        )))
    }
}

fn into_required_string(key: &str, val: JsonValue) -> UpdateResult<String> {
    val.into_string()
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn into_optional_string(key: &str, val: JsonValue) -> UpdateResult<Option<String>> {
    match val {
        JsonValue::Null => Ok(None),
        other => other
            .into_string()
            .map(Some)
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

fn into_required_u64(key: &str, val: &JsonValue) -> UpdateResult<u64> {
    val.as_u64()
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn into_optional_u64(key: &str, val: &JsonValue) -> UpdateResult<Option<u64>> {
    match val {
        JsonValue::Null => Ok(None),
        other => other
            .as_u64()
            .map(Some)
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

fn into_optional_bool(key: &str, val: &JsonValue) -> UpdateResult<Option<bool>> {
    match val {
        JsonValue::Null => Ok(None),
        other => other
            .as_bool()
            .map(Some)
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_channel_index(platform_count: usize) -> ChannelIndex {
        let mut assets = BTreeMap::new();
        for idx in 0..platform_count {
            let platform = format!("linux-x64-{idx}");
            assets.insert(
                platform.clone(),
                ChannelPlatformAsset {
                    platform,
                    manifest_url: format!("https://example.com/manifest-{idx}.json"),
                    manifest_sha256: Some("a".repeat(64)),
                    manifest_size: Some(1024),
                    asset_base_url: Some(String::from("https://example.com/assets")),
                },
            );
        }

        let mut channels = BTreeMap::new();
        channels.insert(
            String::from("stable"),
            ChannelEntry {
                channel: ReleaseChannel::Stable,
                tag: String::from("v1.0.0"),
                version: String::from("1.0.0"),
                prerelease: false,
                published_at: Some(String::from("2026-12-24T00:00:00Z")),
                release_url: Some(String::from("https://example.com/releases/v1.0.0")),
                assets,
            },
        );

        ChannelIndex {
            schema_version: CHANNEL_INDEX_SCHEMA_VERSION,
            repo: String::from("unbound-ui/demo"),
            sequence: 7,
            generated_at: String::from("2026-12-24T00:00:00Z"),
            channels,
            signature_ed25519_hex: None,
        }
    }

    #[test]
    fn roundtrips_channel_index_without_redundant_mutations() {
        let index = sample_channel_index(2);
        let raw = index.to_json_pretty();
        let parsed = ChannelIndex::from_json(&raw).expect("parse channel index");
        assert_eq!(parsed, index);
        assert_eq!(
            parsed.canonical_signing_bytes(),
            index.canonical_signing_bytes()
        );
    }

    #[test]
    fn rejects_channel_index_json_exceeding_max_bytes() {
        let oversized = " ".repeat(MAX_CHANNEL_INDEX_JSON_BYTES + 1);
        let err = ChannelIndex::from_json(&oversized).expect_err("oversized channel index");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));
        assert!(err.to_string().contains("exceeds maximum allowed"));
    }

    #[test]
    fn rejects_channel_index_with_too_many_or_duplicate_channels() {
        let too_many_json = r#"{
            "schema_version": 1,
            "repo": "unbound-ui/demo",
            "sequence": 1,
            "generated_at": "2026-12-24T00:00:00Z",
            "channels": {
                "stable": {"tag": "v1.0.0", "version": "1.0.0", "assets": {}},
                "preview": {"tag": "v1.1.0-rc.1", "version": "1.1.0-rc.1", "prerelease": true, "assets": {}},
                "nightly": {"tag": "v1.2.0-nightly.1", "version": "1.2.0-nightly.1", "prerelease": true, "assets": {}}
            }
        }"#;
        let err = ChannelIndex::from_json(too_many_json).expect_err("too many channels must fail");
        assert!(err.to_string().contains("channel count"));

        let duplicate_json = r#"{
            "schema_version": 1,
            "repo": "unbound-ui/demo",
            "sequence": 1,
            "generated_at": "2026-12-24T00:00:00Z",
            "channels": {
                "stable": {"tag": "v1.0.0", "version": "1.0.0", "assets": {}},
                "stable": {"tag": "v1.0.1", "version": "1.0.1", "assets": {}}
            }
        }"#;
        let dup_err = ChannelIndex::from_json(duplicate_json).expect_err("duplicate channel key");
        assert!(dup_err.to_string().contains("duplicate channel key"));

        let mut manual = sample_channel_index(1);
        manual.channels.insert(
            String::from("preview"),
            ChannelEntry {
                channel: ReleaseChannel::Preview,
                tag: String::from("v1.1.0-rc.1"),
                version: String::from("1.1.0-rc.1"),
                prerelease: true,
                published_at: None,
                release_url: None,
                assets: BTreeMap::new(),
            },
        );
        manual.channels.insert(
            String::from("extra"),
            ChannelEntry {
                channel: ReleaseChannel::Preview,
                tag: String::from("v1.2.0"),
                version: String::from("1.2.0"),
                prerelease: false,
                published_at: None,
                release_url: None,
                assets: BTreeMap::new(),
            },
        );
        let val_err = manual
            .validate()
            .expect_err("manual validate > MAX_CHANNEL_INDEX_CHANNELS");
        assert!(val_err.to_string().contains("channel count"));
    }

    #[test]
    fn enforces_platforms_per_channel_limit() {
        let exact = sample_channel_index(MAX_PLATFORMS_PER_CHANNEL);
        exact.validate().expect("exact MAX_PLATFORMS_PER_CHANNEL");
        let parsed = ChannelIndex::from_json(&exact.to_json_pretty())
            .expect("from_json exact MAX_PLATFORMS_PER_CHANNEL");
        assert_eq!(
            parsed.stable().expect("stable").assets.len(),
            MAX_PLATFORMS_PER_CHANNEL
        );

        let over = sample_channel_index(MAX_PLATFORMS_PER_CHANNEL + 1);
        let val_err = over
            .validate()
            .expect_err("validate > MAX_PLATFORMS_PER_CHANNEL");
        assert!(val_err.to_string().contains("platform count"));

        let json_err = ChannelIndex::from_json(&over.to_json_pretty())
            .expect_err("from_json > MAX_PLATFORMS_PER_CHANNEL");
        assert!(json_err.to_string().contains("platform count"));
    }
}
