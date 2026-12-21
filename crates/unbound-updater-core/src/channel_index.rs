//! 签名的统一静态通道索引（`update-channels.json`）协议契约与验签接口。
//!
//! 本模块保持零第三方依赖，复用 crate 内部轻量 JSON 解析器与 [`ManifestSignatureVerifier`]
//! 验签抽象，定义覆盖 `stable` 与 `preview` 双通道、各平台清单元信息、单调递增 `sequence`
//! 高水位序号、`generated_at` 时间戳及 Ed25519 十六进制签名的统一静态索引结构，
//! 用于多途径版本发现与防冻结回放校验。

use std::collections::BTreeMap;

use crate::error::{UpdateError, UpdateResult};
use crate::json::{JsonValue, parse_json};
use crate::manifest::ManifestSignatureVerifier;
use crate::version::{ReleaseChannel, SemVer};

/// 当前支持的静态通道索引 Schema 版本号。
pub const CHANNEL_INDEX_SCHEMA_VERSION: u32 = 1;

/// 静态通道索引默认发布资产文件名。
pub const CHANNEL_INDEX_FILENAME: &str = "update-channels.json";

/// 通道索引中单个目标平台的增量清单资产元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelPlatformAsset {
    /// 目标平台标识（如 `linux-x64`、`windows-x64`）。
    pub platform: String,
    /// 目标平台增量更新清单下载 URL。
    pub manifest_url: String,
    /// 可选清单文件 SHA-256 小写十六进制摘要（64 位十六进制字符）。
    pub manifest_sha256: Option<String>,
    /// 可选清单文件字节大小。
    pub manifest_size: Option<u64>,
    /// 可选该版本对应平台的资产下载基址（不含末尾斜杠）。
    pub asset_base_url: Option<String>,
}

/// 通道索引中单个发布通道（`stable` 或 `preview`）的当前版本条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelEntry {
    /// 发布通道类型。
    pub channel: ReleaseChannel,
    /// 规范化 Git Tag（如 `v1.2.0`、`v1.3.0-rc.1`）。
    pub tag: String,
    /// 语义化版本号字符串（须可通过 [`SemVer::parse`] 校验）。
    pub version: String,
    /// 是否为预发布版本。
    pub prerelease: bool,
    /// 可选 RFC 3339 发布时间戳。
    pub published_at: Option<String>,
    /// 可选发布详情页 URL。
    pub release_url: Option<String>,
    /// 按平台标识索引的清单元信息表（使用 `BTreeMap` 保证序列化与签名字节顺序确定）。
    pub assets: BTreeMap<String, ChannelPlatformAsset>,
}

impl ChannelEntry {
    /// 解析该通道条目对应的 [`SemVer`] 版本号。
    pub fn semver(&self) -> UpdateResult<SemVer> {
        SemVer::parse(&self.version)
    }

    /// 按平台标识查询对应的清单元信息。
    #[must_use]
    pub fn find_platform_asset(&self, platform: &str) -> Option<&ChannelPlatformAsset> {
        self.assets.get(platform)
    }
}

/// 统一单文件静态通道索引（`update-channels.json`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelIndex {
    /// 协议版本号，固定为 [`CHANNEL_INDEX_SCHEMA_VERSION`]（`1`）。
    pub schema_version: u32,
    /// 目标仓库标识（`owner/repo`）。
    pub repo: String,
    /// 单调递增索引序号，供客户端持久化高水位线并抵御陈旧镜像回放冻结攻击。
    pub sequence: u64,
    /// RFC 3339 索引生成时间戳。
    pub generated_at: String,
    /// 各通道当前版本条目映射（键仅允许 `stable` 或 `preview`）。
    pub channels: BTreeMap<String, ChannelEntry>,
    /// 可选 Ed25519 十六进制签名（128 位十六进制字符，对应 64 字节签名）。
    pub signature_ed25519_hex: Option<String>,
}

impl ChannelIndex {
    /// 序列化为确定性、2 空格缩进的 JSON 文本。
    #[must_use]
    pub fn to_json_pretty(&self) -> String {
        self.to_json_value(true).to_pretty_string()
    }

    /// 构造用于签名与验签的确定性紧凑字节载荷（自动剥离 `signature_ed25519_hex` 字段）。
    #[must_use]
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        self.to_json_value(false).to_compact_string().into_bytes()
    }

    /// 按 [`ReleaseChannel`] 获取对应通道条目。
    #[must_use]
    pub fn channel(&self, channel: ReleaseChannel) -> Option<&ChannelEntry> {
        self.channels.get(channel_key(channel))
    }

    /// 获取 `stable` 通道条目。
    #[must_use]
    pub fn stable(&self) -> Option<&ChannelEntry> {
        self.channel(ReleaseChannel::Stable)
    }

    /// 获取 `preview` 通道条目。
    #[must_use]
    pub fn preview(&self) -> Option<&ChannelEntry> {
        self.channel(ReleaseChannel::Preview)
    }

    /// 解析 JSON 文本为 [`ChannelIndex`] 并执行严格结构与字段合法性校验。
    pub fn from_json(raw: &str) -> UpdateResult<Self> {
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
        let map = root.as_object_map().map_err(UpdateError::InvalidManifest)?;

        let schema_u64 = required_u64(&map, "schema_version")?;
        let schema_version = u32::try_from(schema_u64).map_err(|_| {
            UpdateError::InvalidManifest(String::from("schema_version out of u32"))
        })?;
        let repo = required_string(&map, "repo")?;
        let sequence = required_u64(&map, "sequence")?;
        let generated_at = required_string(&map, "generated_at")?;

        let channels_val = map.get("channels").ok_or_else(|| {
            UpdateError::InvalidManifest(String::from("missing field `channels`"))
        })?;
        let channels_map = channels_val
            .as_object_map()
            .map_err(UpdateError::InvalidManifest)?;

        let mut channels = BTreeMap::new();
        for (key, val) in channels_map {
            let channel = parse_channel_key(&key)?;
            let obj = val.as_object_map().map_err(UpdateError::InvalidManifest)?;
            let tag = required_string(&obj, "tag")?;
            let version = required_string(&obj, "version")?;
            let prerelease = optional_bool(&obj, "prerelease")?.unwrap_or(false);
            let published_at = optional_string(&obj, "published_at")?;
            let release_url = optional_string(&obj, "release_url")?;

            let assets_val = obj.get("assets").ok_or_else(|| {
                UpdateError::InvalidManifest(format!("missing field `channels.{key}.assets`"))
            })?;
            let assets_map = assets_val
                .as_object_map()
                .map_err(UpdateError::InvalidManifest)?;

            let mut assets = BTreeMap::new();
            for (platform_key, asset_val) in assets_map {
                let asset_obj = asset_val
                    .as_object_map()
                    .map_err(UpdateError::InvalidManifest)?;
                let platform = optional_string(&asset_obj, "platform")?
                    .unwrap_or_else(|| platform_key.clone());
                if platform != platform_key {
                    return Err(UpdateError::InvalidManifest(format!(
                        "channel `{key}` asset key `{platform_key}` does not match platform `{platform}`"
                    )));
                }
                let manifest_url = required_string(&asset_obj, "manifest_url")?;
                let manifest_sha256 = optional_string(&asset_obj, "manifest_sha256")?;
                let manifest_size = optional_u64(&asset_obj, "manifest_size")?;
                let asset_base_url = optional_string(&asset_obj, "asset_base_url")?;

                assets.insert(
                    platform_key,
                    ChannelPlatformAsset {
                        platform,
                        manifest_url,
                        manifest_sha256,
                        manifest_size,
                        asset_base_url,
                    },
                );
            }

            channels.insert(
                key,
                ChannelEntry {
                    channel,
                    tag,
                    version,
                    prerelease,
                    published_at,
                    release_url,
                    assets,
                },
            );
        }

        let signature_ed25519_hex = optional_string(&map, "signature_ed25519_hex")?;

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

    /// 校验静态通道索引协议版本、必填字段、通道语义一致性、SHA-256 与签名格式。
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
                    validate_sha256_hex(&format!("channels.{key}.assets.{platform_key}"), sha)?;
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

    /// 使用外部验签器校验索引中的 `signature_ed25519_hex` 字段。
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

/// 解析静态通道索引 JSON 并强制执行 Ed25519 签名校验（Fail-Closed）。
pub fn parse_and_verify_channel_index(
    raw: &str,
    verifier: &dyn ManifestSignatureVerifier,
) -> UpdateResult<ChannelIndex> {
    let index = ChannelIndex::from_json(raw)?;
    index.verify_signature(verifier)?;
    Ok(index)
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

fn validate_sha256_hex(label: &str, raw: &str) -> UpdateResult<()> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(UpdateError::InvalidManifest(format!(
            "invalid SHA-256 hex digest for `{label}`"
        )))
    }
}

fn required_string(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<String> {
    map.get(key)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("missing field `{key}`")))?
        .as_str()
        .map(str::to_string)
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn optional_string(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<Option<String>> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

fn required_u64(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<u64> {
    map.get(key)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("missing field `{key}`")))?
        .as_u64()
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn optional_u64(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<Option<u64>> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

fn optional_bool(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<Option<bool>> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}
