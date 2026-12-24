//! 增量更新清单协议（`UpdateManifest` v1）、增量更新规划器（[`UpdatePlan`]）、
//! 端到端增量应用执行器与发布打包器。
//!
//! 本模块保持零第三方依赖，提供：
//! - Schema v1 JSON 序列化、反序列化、安全相对路径校验与可选 Ed25519 验签抽象；
//! - 基于本地文件 SHA-256 的确定性增量规划（`Skip` / `ApplyDelta` / `DownloadFull` / `Remove`）与收益统计；
//! - 支持差分失败单文件无缝回退完整包的事务性原子更新执行器；
//! - 供 CLI 与 CI 发布流水线复用的 `pack_manifest` 打包与 `verify_manifest_assets` 校验实现。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::archive::{is_safe_relative_path, sanitize_relative_path};
use crate::checksum::{ChecksumVerifier, sha256_file, sha256_file_and_len, sha256_hex};
use crate::delta::{
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_PATCH_THRESHOLD, DELTA_ALGORITHM_V1, apply_delta,
    compress_bytes, decompress_bytes, generate_delta_with_threshold,
};
use crate::error::{UpdateError, UpdateResult};
use crate::json::{JsonValue, parse_json};
use crate::layout::{FileReplacement, apply_file_transaction};
use crate::source::ReleaseSource;
use crate::version::SemVer;

/// 当前支持的增量更新清单 Schema 版本号。
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// 单个增量更新清单 JSON 原文体积上限（16 MiB，防超大恶意清单触发解析 OOM）。
pub const MAX_MANIFEST_JSON_BYTES: usize = 16 * 1024 * 1024;

/// 单个增量更新清单允许包含的最大文件条目数（同时约束 `files`、`removed_files` 与 `components`）。
pub const MAX_MANIFEST_FILES: usize = 16_384;

/// 单个目标文件允许关联的最大差分补丁数量（覆盖滑动窗口历史版本）。
pub const MAX_DELTAS_PER_FILE: usize = 64;

/// 单个清单允许携带的发布说明最大字节数（64 KiB，防恶意超大文本）。
pub const MAX_RELEASE_NOTES_BYTES: usize = 64 * 1024;

static DELTA_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 全量兜底包元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullPackage {
    /// 全量包下载地址。
    pub url: String,
    /// 全量包小写十六进制 SHA-256 摘要。
    pub sha256: String,
    /// 全量包字节大小。
    pub size: u64,
    /// 归档/压缩格式（如 `tar.gz`、`zip`、`none`）。
    pub compression: String,
}

/// 逻辑组件策略声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSpec {
    /// 组件标识符（通常对应顶层目录名或逻辑分组名）。
    pub id: String,
    /// 是否启用跨版本不可变 URL 复用策略。
    pub immutable: bool,
}

/// 目标版本中的单个文件条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    /// 相对应用根目录的规范化 POSIX 路径（以 `/` 分隔）。
    pub path: String,
    /// 还原后目标文件的完整 SHA-256 小写十六进制摘要。
    pub sha256: String,
    /// 还原后目标文件的字节大小。
    pub size: u64,
    /// 在类 Unix 平台上是否需要可执行权限位。
    pub executable: bool,
    /// 所属逻辑组件 ID。
    pub component: String,
    /// 完整单文件归档下载 URL（不可变组件可复用历史 Release URL）。
    pub archive_url: String,
    /// 下载归档的 SHA-256 小写十六进制摘要。
    pub archive_sha256: String,
    /// 下载归档的字节大小。
    pub archive_size: u64,
    /// 单文件归档压缩方式（如 `none`、`lz`）。
    pub compression: String,
}

/// 针对单个目标文件的二进制差分补丁条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaPatch {
    /// 目标文件相对路径（必须与 `files` 中某条目精确对应）。
    pub target_path: String,
    /// 基线来源版本号。
    pub from_version: String,
    /// 基线文件的 SHA-256 小写十六进制摘要。
    pub from_sha256: String,
    /// 补丁还原后的预期目标文件 SHA-256。
    pub target_sha256: String,
    /// 差分算法标识（默认 `pengj-delta-v1`）。
    pub algorithm: String,
    /// 差分补丁文件下载 URL。
    pub patch_url: String,
    /// 差分补丁文件 SHA-256 小写十六进制摘要。
    pub patch_sha256: String,
    /// 差分补丁文件字节大小。
    pub patch_size: u64,
}

/// 增量更新清单协议（Schema v1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateManifest {
    /// 清单协议版本，固定为 [`MANIFEST_SCHEMA_VERSION`]（`1`）。
    pub schema_version: u32,
    /// 目标语义化版本号（如 `1.2.0`）。
    pub version: String,
    /// 发布通道（如 `stable`、`beta`）。
    pub channel: String,
    /// 目标平台标识（如 `linux-x64`、`windows-x64`）。
    pub platform: String,
    /// RFC 3339 发布时间戳。
    pub published_at: String,
    /// 可选全量兜底包元信息。
    pub full_package: Option<FullPackage>,
    /// 可选逻辑组件策略声明列表。
    pub components: Vec<ComponentSpec>,
    /// 目标版本完整文件清单。
    pub files: Vec<ManifestFile>,
    /// 滑动窗口二进制差分补丁列表。
    pub deltas: Vec<DeltaPatch>,
    /// 相对历史版本已废弃、需要在更新时事务性删除的文件相对路径列表。
    pub removed_files: Vec<String>,
    /// 可选最低兼容启动器语义化版本号（双轨更新兼容门禁，缺省为 `None`）。
    pub min_launcher_version: Option<String>,
    /// 可选版本发布说明（Markdown 或纯文本，供启动器展示更新日志）。
    pub release_notes: Option<String>,
    /// 可选 Ed25519 十六进制签名（128 位十六进制字符串，对应 64 字节签名）。
    pub signature_ed25519_hex: Option<String>,
}

/// 可选 Ed25519 清单签名校验抽象接缝。
///
/// 消费方可在不给核心库引入加密重依赖的前提下，按需注入外部 Ed25519 验签实现。
pub trait ManifestSignatureVerifier {
    /// 校验规范化清单字节载荷与十六进制 Ed25519 签名是否匹配。
    fn verify(&self, canonical_payload: &[u8], signature_hex: &str) -> UpdateResult<()>;
}

impl UpdateManifest {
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

    /// 解析 JSON 文本为 [`UpdateManifest`] 并执行严格结构与路径安全校验。
    pub fn from_json(raw: &str) -> UpdateResult<Self> {
        if raw.len() > MAX_MANIFEST_JSON_BYTES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest JSON size {} exceeds safety limit {MAX_MANIFEST_JSON_BYTES}",
                raw.len()
            )));
        }
        let root = parse_json(raw).map_err(UpdateError::InvalidManifest)?;
        let map = root.as_object_map().map_err(UpdateError::InvalidManifest)?;

        let schema_u64 = required_u64(&map, "schema_version")?;
        let schema_version = u32::try_from(schema_u64)
            .map_err(|_| UpdateError::InvalidManifest(String::from("schema_version out of u32")))?;
        let version = required_string(&map, "version")?;
        let channel = required_string(&map, "channel")?;
        let platform = required_string(&map, "platform")?;
        let published_at = required_string(&map, "published_at")?;

        let full_package = match map.get("full_package") {
            None | Some(JsonValue::Null) => None,
            Some(val) => {
                let pkg = val.as_object_map().map_err(UpdateError::InvalidManifest)?;
                let compression = optional_string(&pkg, "compression")?
                    .or(optional_string(&pkg, "format")?)
                    .unwrap_or_else(|| String::from("none"));
                Some(FullPackage {
                    url: required_string(&pkg, "url")?,
                    sha256: required_string(&pkg, "sha256")?,
                    size: required_u64(&pkg, "size")?,
                    compression,
                })
            }
        };

        let mut components = Vec::new();
        if let Some(comp_val) = map.get("components")
            && !matches!(comp_val, JsonValue::Null)
        {
            let comp_arr = comp_val.as_array().map_err(UpdateError::InvalidManifest)?;
            if comp_arr.len() > MAX_MANIFEST_FILES {
                return Err(UpdateError::InvalidManifest(format!(
                    "manifest components count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                    comp_arr.len()
                )));
            }
            components.reserve(comp_arr.len());
            for item in comp_arr {
                let obj = item.as_object_map().map_err(UpdateError::InvalidManifest)?;
                components.push(ComponentSpec {
                    id: required_string(&obj, "id")?,
                    immutable: optional_bool(&obj, "immutable")?.unwrap_or(false),
                });
            }
        }

        let files_val = map
            .get("files")
            .ok_or_else(|| UpdateError::InvalidManifest(String::from("missing field `files`")))?;
        let files_arr = files_val.as_array().map_err(UpdateError::InvalidManifest)?;
        if files_arr.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                files_arr.len()
            )));
        }
        let mut files = Vec::with_capacity(files_arr.len());
        for item in files_arr {
            let obj = item.as_object_map().map_err(UpdateError::InvalidManifest)?;
            files.push(ManifestFile {
                path: required_string(&obj, "path")?,
                sha256: required_string(&obj, "sha256")?,
                size: required_u64(&obj, "size")?,
                executable: required_bool(&obj, "executable")?,
                component: required_string(&obj, "component")?,
                archive_url: required_string(&obj, "archive_url")?,
                archive_sha256: required_string(&obj, "archive_sha256")?,
                archive_size: required_u64(&obj, "archive_size")?,
                compression: required_string(&obj, "compression")?,
            });
        }

        let mut deltas = Vec::new();
        if let Some(deltas_val) = map.get("deltas")
            && !matches!(deltas_val, JsonValue::Null)
        {
            let deltas_arr = deltas_val
                .as_array()
                .map_err(UpdateError::InvalidManifest)?;
            let max_total_deltas = files.len().saturating_mul(MAX_DELTAS_PER_FILE);
            if deltas_arr.len() > max_total_deltas {
                return Err(UpdateError::InvalidManifest(format!(
                    "manifest deltas count {} exceeds safety limit {max_total_deltas} ({MAX_DELTAS_PER_FILE} per file)",
                    deltas_arr.len()
                )));
            }
            deltas.reserve(deltas_arr.len());
            for item in deltas_arr {
                let obj = item.as_object_map().map_err(UpdateError::InvalidManifest)?;
                let target_path = match optional_string(&obj, "target_path")? {
                    Some(p) => p,
                    None => required_string(&obj, "path")?,
                };
                deltas.push(DeltaPatch {
                    target_path,
                    from_version: required_string(&obj, "from_version")?,
                    from_sha256: required_string(&obj, "from_sha256")?,
                    target_sha256: required_string(&obj, "target_sha256")?,
                    algorithm: required_string(&obj, "algorithm")?,
                    patch_url: required_string(&obj, "patch_url")?,
                    patch_sha256: required_string(&obj, "patch_sha256")?,
                    patch_size: required_u64(&obj, "patch_size")?,
                });
            }
        }

        let mut removed_files = Vec::new();
        if let Some(rem_val) = map.get("removed_files")
            && !matches!(rem_val, JsonValue::Null)
        {
            let rem_arr = rem_val.as_array().map_err(UpdateError::InvalidManifest)?;
            if rem_arr.len() > MAX_MANIFEST_FILES {
                return Err(UpdateError::InvalidManifest(format!(
                    "manifest removed_files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                    rem_arr.len()
                )));
            }
            removed_files.reserve(rem_arr.len());
            for item in rem_arr {
                removed_files.push(
                    item.as_str()
                        .map_err(UpdateError::InvalidManifest)?
                        .to_string(),
                );
            }
        }

        let min_launcher_version = optional_string(&map, "min_launcher_version")?;
        let release_notes =
            optional_string(&map, "release_notes")?.filter(|notes| !notes.trim().is_empty());
        let signature_ed25519_hex = optional_string(&map, "signature_ed25519_hex")?;

        let manifest = Self {
            schema_version,
            version,
            channel,
            platform,
            published_at,
            full_package,
            components,
            files,
            deltas,
            removed_files,
            min_launcher_version,
            release_notes,
            signature_ed25519_hex,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// 校验清单协议版本、语义化版本、哈希格式、相对路径安全及交叉引用一致性。
    pub fn validate(&self) -> UpdateResult<()> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported schema_version {}, expected {MANIFEST_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        SemVer::parse(&self.version)?;
        if self.channel.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "manifest channel must not be empty",
            )));
        }
        if self.platform.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "manifest platform must not be empty",
            )));
        }
        if self.published_at.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "manifest published_at must not be empty",
            )));
        }

        if let Some(pkg) = &self.full_package {
            if pkg.url.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(String::from(
                    "full_package.url must not be empty",
                )));
            }
            validate_sha256_hex("full_package.sha256", &pkg.sha256)?;
        }

        if self.components.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest components count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                self.components.len()
            )));
        }
        if self.files.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                self.files.len()
            )));
        }
        if self.removed_files.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest removed_files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                self.removed_files.len()
            )));
        }
        let max_total_deltas = self.files.len().saturating_mul(MAX_DELTAS_PER_FILE);
        if self.deltas.len() > max_total_deltas {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest deltas count {} exceeds safety limit {max_total_deltas} ({MAX_DELTAS_PER_FILE} per file)",
                self.deltas.len()
            )));
        }

        let mut file_map: BTreeMap<String, &ManifestFile> = BTreeMap::new();
        for file in &self.files {
            let norm = validate_manifest_path(&file.path)?;
            if file_map.insert(norm.clone(), file).is_some() {
                return Err(UpdateError::InvalidManifest(format!(
                    "duplicate file path in manifest: `{norm}`"
                )));
            }
            validate_sha256_hex(&file.path, &file.sha256)?;
            validate_sha256_hex(&file.archive_url, &file.archive_sha256)?;
            if file.archive_url.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty archive_url for `{}`",
                    file.path
                )));
            }
            if file.component.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty component for `{}`",
                    file.path
                )));
            }
            if !matches!(file.compression.as_str(), "none" | "lz") {
                return Err(UpdateError::InvalidManifest(format!(
                    "unsupported file compression `{}` for `{}`",
                    file.compression, file.path
                )));
            }
        }

        let mut removed_set = BTreeSet::new();
        for rem in &self.removed_files {
            let norm = validate_manifest_path(rem)?;
            if !removed_set.insert(norm.clone()) {
                return Err(UpdateError::InvalidManifest(format!(
                    "duplicate path in removed_files: `{norm}`"
                )));
            }
            if file_map.contains_key(&norm) {
                return Err(UpdateError::InvalidManifest(format!(
                    "path `{norm}` cannot appear in both files and removed_files"
                )));
            }
        }

        let mut deltas_per_file: BTreeMap<String, usize> = BTreeMap::new();
        for delta in &self.deltas {
            let norm = validate_manifest_path(&delta.target_path)?;
            let Some(target_file) = file_map.get(&norm) else {
                return Err(UpdateError::InvalidManifest(format!(
                    "delta target_path `{norm}` does not exist in files"
                )));
            };
            let count = deltas_per_file.entry(norm.clone()).or_insert(0);
            *count += 1;
            if *count > MAX_DELTAS_PER_FILE {
                return Err(UpdateError::InvalidManifest(format!(
                    "delta count for `{norm}` exceeds safety limit {MAX_DELTAS_PER_FILE}"
                )));
            }
            validate_sha256_hex("delta.from_sha256", &delta.from_sha256)?;
            validate_sha256_hex("delta.target_sha256", &delta.target_sha256)?;
            validate_sha256_hex("delta.patch_sha256", &delta.patch_sha256)?;
            if !delta
                .target_sha256
                .eq_ignore_ascii_case(&target_file.sha256)
            {
                return Err(UpdateError::InvalidManifest(format!(
                    "delta target_sha256 for `{norm}` does not match files entry"
                )));
            }
            if delta.algorithm.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty delta algorithm for `{norm}`"
                )));
            }
            if delta.patch_url.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty patch_url for `{norm}`"
                )));
            }
        }

        if let Some(min_launcher) = &self.min_launcher_version {
            SemVer::parse(min_launcher).map_err(|err| {
                UpdateError::InvalidManifest(format!("invalid min_launcher_version: {err}"))
            })?;
        }

        if let Some(notes) = &self.release_notes
            && notes.len() > MAX_RELEASE_NOTES_BYTES
        {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest release_notes length {} exceeds safety limit {MAX_RELEASE_NOTES_BYTES}",
                notes.len()
            )));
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

    /// 使用外部验签器校验清单中的 `signature_ed25519_hex` 字段。
    pub fn verify_signature(&self, verifier: &dyn ManifestSignatureVerifier) -> UpdateResult<()> {
        let Some(sig) = &self.signature_ed25519_hex else {
            return Err(UpdateError::Signature(String::from(
                "manifest does not contain signature_ed25519_hex",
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
            (
                String::from("version"),
                JsonValue::String(self.version.clone()),
            ),
            (
                String::from("channel"),
                JsonValue::String(self.channel.clone()),
            ),
            (
                String::from("platform"),
                JsonValue::String(self.platform.clone()),
            ),
            (
                String::from("published_at"),
                JsonValue::String(self.published_at.clone()),
            ),
        ];

        if let Some(pkg) = &self.full_package {
            root.push((
                String::from("full_package"),
                JsonValue::Object(vec![
                    (String::from("url"), JsonValue::String(pkg.url.clone())),
                    (
                        String::from("sha256"),
                        JsonValue::String(pkg.sha256.to_ascii_lowercase()),
                    ),
                    (String::from("size"), JsonValue::Uint(pkg.size)),
                    (
                        String::from("compression"),
                        JsonValue::String(pkg.compression.clone()),
                    ),
                ]),
            ));
        }

        if !self.components.is_empty() {
            let items = self
                .components
                .iter()
                .map(|c| {
                    JsonValue::Object(vec![
                        (String::from("id"), JsonValue::String(c.id.clone())),
                        (String::from("immutable"), JsonValue::Bool(c.immutable)),
                    ])
                })
                .collect();
            root.push((String::from("components"), JsonValue::Array(items)));
        }

        let file_items = self
            .files
            .iter()
            .map(|f| {
                JsonValue::Object(vec![
                    (String::from("path"), JsonValue::String(f.path.clone())),
                    (
                        String::from("sha256"),
                        JsonValue::String(f.sha256.to_ascii_lowercase()),
                    ),
                    (String::from("size"), JsonValue::Uint(f.size)),
                    (String::from("executable"), JsonValue::Bool(f.executable)),
                    (
                        String::from("component"),
                        JsonValue::String(f.component.clone()),
                    ),
                    (
                        String::from("archive_url"),
                        JsonValue::String(f.archive_url.clone()),
                    ),
                    (
                        String::from("archive_sha256"),
                        JsonValue::String(f.archive_sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("archive_size"),
                        JsonValue::Uint(f.archive_size),
                    ),
                    (
                        String::from("compression"),
                        JsonValue::String(f.compression.clone()),
                    ),
                ])
            })
            .collect();
        root.push((String::from("files"), JsonValue::Array(file_items)));

        let delta_items = self
            .deltas
            .iter()
            .map(|d| {
                JsonValue::Object(vec![
                    (
                        String::from("target_path"),
                        JsonValue::String(d.target_path.clone()),
                    ),
                    (
                        String::from("from_version"),
                        JsonValue::String(d.from_version.clone()),
                    ),
                    (
                        String::from("from_sha256"),
                        JsonValue::String(d.from_sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("target_sha256"),
                        JsonValue::String(d.target_sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("algorithm"),
                        JsonValue::String(d.algorithm.clone()),
                    ),
                    (
                        String::from("patch_url"),
                        JsonValue::String(d.patch_url.clone()),
                    ),
                    (
                        String::from("patch_sha256"),
                        JsonValue::String(d.patch_sha256.to_ascii_lowercase()),
                    ),
                    (String::from("patch_size"), JsonValue::Uint(d.patch_size)),
                ])
            })
            .collect();
        root.push((String::from("deltas"), JsonValue::Array(delta_items)));

        let removed_items = self
            .removed_files
            .iter()
            .map(|p| JsonValue::String(p.clone()))
            .collect();
        root.push((
            String::from("removed_files"),
            JsonValue::Array(removed_items),
        ));

        if let Some(min_launcher) = &self.min_launcher_version {
            root.push((
                String::from("min_launcher_version"),
                JsonValue::String(min_launcher.clone()),
            ));
        }

        if let Some(notes) = &self.release_notes
            && !notes.trim().is_empty()
        {
            root.push((
                String::from("release_notes"),
                JsonValue::String(notes.clone()),
            ));
        }

        if include_signature && let Some(sig) = &self.signature_ed25519_hex {
            root.push((
                String::from("signature_ed25519_hex"),
                JsonValue::String(sig.to_ascii_lowercase()),
            ));
        }

        JsonValue::Object(root)
    }
}

/// 针对单个文件的确定性增量更新动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAction {
    /// 本地文件存在且 SHA-256 与目标一致，免下载。
    Skip {
        /// 相对路径。
        path: String,
        /// 已命中的 SHA-256 摘要。
        sha256: String,
        /// 文件大小（字节）。
        size: u64,
    },
    /// 本地文件命中某条差分补丁基线，优先下载差分补丁并在失败时无缝回退至 `fallback_full`。
    ApplyDelta {
        /// 相对路径。
        path: String,
        /// 命中的二进制差分补丁条目。
        delta: DeltaPatch,
        /// 差分失败时的单文件完整归档回退元信息。
        fallback_full: ManifestFile,
    },
    /// 本地缺失或无匹配差分补丁，下载该文件的完整单文件归档。
    DownloadFull {
        /// 目标文件完整元信息。
        file: ManifestFile,
    },
    /// 存在于 `removed_files` 且本地存在，将在原子事务中删除。
    Remove {
        /// 待删除文件的相对路径。
        path: String,
    },
}

/// 增量更新计划的字节与数量统计摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct PlanSummary {
    /// 目标版本清单中的总文件数。
    pub total_files: usize,
    /// 免下载跳过的文件数。
    pub skip_count: usize,
    /// 计划采用差分补丁更新的文件数。
    pub delta_count: usize,
    /// 计划下载完整单文件归档的文件数。
    pub download_full_count: usize,
    /// 计划删除的废弃文件数。
    pub remove_count: usize,
    /// 本次预计需要下载的总字节数（差分补丁 + 完整单文件归档）。
    pub download_bytes: u64,
    /// 因本地哈希命中而跳过下载的归档字节数。
    pub skipped_bytes: u64,
    /// 若不做增量复用与差分，全量下载全部单文件归档所需的总字节数。
    pub full_equivalent_bytes: u64,
    /// 本次增量策略节省的下载字节数。
    pub saved_bytes: u64,
    /// 下载流量节省比例（`0.0..=1.0`）。
    pub savings_ratio: f64,
}

/// 给定本地应用目录与远端清单后生成的确定性更新计划。
#[derive(Debug, Clone, PartialEq)]
pub struct UpdatePlan {
    /// 目标版本号。
    pub target_version: String,
    /// 目标发布通道。
    pub channel: String,
    /// 目标平台标识。
    pub platform: String,
    /// 逐文件动作列表。
    pub actions: Vec<PlanAction>,
    /// 统计摘要。
    pub summary: PlanSummary,
}

/// 扫描本地应用目录 `app_dir` 与远端 [`UpdateManifest`]，生成确定性增量 [`UpdatePlan`]。
pub fn plan_update(
    app_dir: &Path,
    manifest: &UpdateManifest,
    current_version: Option<&str>,
) -> UpdateResult<UpdatePlan> {
    manifest.validate()?;

    let normalized_current = current_version
        .and_then(|v| SemVer::parse(v).ok())
        .map(|v| v.to_version_string());

    // 预构建按目标路径分组的差分补丁索引，消除规划阶段 O(files * deltas) 二次扫描
    let mut deltas_by_path: BTreeMap<&str, Vec<&DeltaPatch>> = BTreeMap::new();
    for delta in &manifest.deltas {
        deltas_by_path
            .entry(delta.target_path.as_str())
            .or_default()
            .push(delta);
    }

    let mut actions = Vec::with_capacity(manifest.files.len() + manifest.removed_files.len());
    let mut skip_count = 0usize;
    let mut delta_count = 0usize;
    let mut download_full_count = 0usize;
    let mut remove_count = 0usize;
    let mut download_bytes = 0u64;
    let mut skipped_bytes = 0u64;
    let mut full_equivalent_bytes = 0u64;

    for file in &manifest.files {
        full_equivalent_bytes = full_equivalent_bytes.saturating_add(file.archive_size);
        let safe_rel = sanitize_relative_path(Path::new(&file.path))
            .ok_or_else(|| UpdateError::UnsafePath(file.path.clone()))?;
        let local_path = app_dir.join(safe_rel);

        if local_path.is_file() {
            let local_sha = sha256_file(&local_path)?;
            if local_sha.eq_ignore_ascii_case(&file.sha256) {
                skip_count += 1;
                skipped_bytes = skipped_bytes.saturating_add(file.archive_size);
                actions.push(PlanAction::Skip {
                    path: file.path.clone(),
                    sha256: local_sha,
                    size: file.size,
                });
                continue;
            }

            // 按基线 SHA-256 精确匹配候选补丁；多条命中时优先匹配当前版本号，其次选体积最小者
            let matched_delta = deltas_by_path
                .get(file.path.as_str())
                .into_iter()
                .flat_map(|candidates| candidates.iter().copied())
                .filter(|d| {
                    d.from_sha256.eq_ignore_ascii_case(&local_sha)
                        && d.target_sha256.eq_ignore_ascii_case(&file.sha256)
                })
                .min_by_key(|d| {
                    let version_rank = match &normalized_current {
                        Some(cur)
                            if SemVer::parse(&d.from_version)
                                .map(|v| v.to_version_string())
                                .ok()
                                .as_deref()
                                == Some(cur.as_str()) =>
                        {
                            0u8
                        }
                        _ => 1u8,
                    };
                    (version_rank, d.patch_size)
                })
                .cloned();

            if let Some(delta) = matched_delta {
                delta_count += 1;
                download_bytes = download_bytes.saturating_add(delta.patch_size);
                actions.push(PlanAction::ApplyDelta {
                    path: file.path.clone(),
                    delta,
                    fallback_full: file.clone(),
                });
            } else {
                download_full_count += 1;
                download_bytes = download_bytes.saturating_add(file.archive_size);
                actions.push(PlanAction::DownloadFull { file: file.clone() });
            }
        } else {
            download_full_count += 1;
            download_bytes = download_bytes.saturating_add(file.archive_size);
            actions.push(PlanAction::DownloadFull { file: file.clone() });
        }
    }

    for rem in &manifest.removed_files {
        let safe_rel = sanitize_relative_path(Path::new(rem))
            .ok_or_else(|| UpdateError::UnsafePath(rem.clone()))?;
        let local_path = app_dir.join(safe_rel);
        if fs::symlink_metadata(&local_path).is_ok() {
            remove_count += 1;
            actions.push(PlanAction::Remove { path: rem.clone() });
        }
    }

    let saved_bytes = full_equivalent_bytes.saturating_sub(download_bytes);
    let savings_ratio = if full_equivalent_bytes == 0 {
        0.0
    } else {
        saved_bytes as f64 / full_equivalent_bytes as f64
    };

    Ok(UpdatePlan {
        target_version: manifest.version.clone(),
        channel: manifest.channel.clone(),
        platform: manifest.platform.clone(),
        actions,
        summary: PlanSummary {
            total_files: manifest.files.len(),
            skip_count,
            delta_count,
            download_full_count,
            remove_count,
            download_bytes,
            skipped_bytes,
            full_equivalent_bytes,
            saved_bytes,
            savings_ratio,
        },
    })
}

/// 端到端增量更新执行结果报告。
#[derive(Debug, Clone, PartialEq)]
pub struct DeltaApplyReport {
    /// 已落盘的目标版本号。
    pub target_version: String,
    /// 免下载跳过的文件相对路径列表。
    pub skipped_paths: Vec<String>,
    /// 成功通过二进制差分还原的文件相对路径列表。
    pub delta_applied_paths: Vec<String>,
    /// 直接下载完整单文件归档的文件相对路径列表。
    pub full_downloaded_paths: Vec<String>,
    /// 差分失败后自动回退至完整单文件归档并成功落盘的文件相对路径列表。
    pub fallback_to_full_paths: Vec<String>,
    /// 本次事务性删除的废弃文件相对路径列表。
    pub removed_paths: Vec<String>,
    /// 执行前的增量规划摘要。
    pub summary: PlanSummary,
}

/// 按 [`UpdateManifest`] 执行完整的增量更新：
/// 规划 -> 下载校验 -> staging 还原（差分失败自动单文件回退完整包）-> 完整 SHA-256 核验 -> 原子事务替换与删除。
pub fn apply_manifest_update<S: ReleaseSource>(
    source: &S,
    app_dir: &Path,
    manifest: &UpdateManifest,
    current_version: Option<&str>,
) -> UpdateResult<DeltaApplyReport> {
    let plan = plan_update(app_dir, manifest, current_version)?;
    fs::create_dir_all(app_dir)?;

    let seq = DELTA_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = app_dir.join(format!(".pengj-delta-stage-{}-{seq}", std::process::id()));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir)?;

    let result = execute_staged_plan(source, app_dir, &staging_dir, &plan);
    let _ = fs::remove_dir_all(&staging_dir);
    result
}

fn execute_staged_plan<S: ReleaseSource>(
    source: &S,
    app_dir: &Path,
    staging_dir: &Path,
    plan: &UpdatePlan,
) -> UpdateResult<DeltaApplyReport> {
    let mut skipped_paths = Vec::new();
    let mut delta_applied_paths = Vec::new();
    let mut full_downloaded_paths = Vec::new();
    let mut fallback_to_full_paths = Vec::new();
    let mut removed_rel_paths = Vec::new();

    let mut replacements = Vec::new();
    let mut removals = Vec::new();

    for (idx, action) in plan.actions.iter().enumerate() {
        match action {
            PlanAction::Skip { path, .. } => {
                skipped_paths.push(path.clone());
            }
            PlanAction::ApplyDelta {
                path,
                delta,
                fallback_full,
            } => {
                let safe_rel = sanitize_relative_path(Path::new(path))
                    .ok_or_else(|| UpdateError::UnsafePath(path.clone()))?;
                let local_dest = app_dir.join(&safe_rel);
                let delta_attempt =
                    try_reconstruct_via_delta(source, &local_dest, delta, fallback_full);
                let final_bytes = match delta_attempt {
                    Ok(bytes) => {
                        delta_applied_paths.push(path.clone());
                        bytes
                    }
                    Err(_) => {
                        // 差分下载、哈希校验或还原任一步失败均自动单文件回退至完整归档
                        let bytes = download_and_verify_full_file(source, fallback_full)?;
                        fallback_to_full_paths.push(path.clone());
                        bytes
                    }
                };
                let staged = staging_dir.join(format!("item-{idx}.bin"));
                fs::write(&staged, &final_bytes)?;
                replacements.push(FileReplacement {
                    staged,
                    dest: local_dest,
                    expected_sha256: Some(fallback_full.sha256.clone()),
                    executable: fallback_full.executable,
                });
            }
            PlanAction::DownloadFull { file } => {
                let safe_rel = sanitize_relative_path(Path::new(&file.path))
                    .ok_or_else(|| UpdateError::UnsafePath(file.path.clone()))?;
                let bytes = download_and_verify_full_file(source, file)?;
                let staged = staging_dir.join(format!("item-{idx}.bin"));
                fs::write(&staged, &bytes)?;
                replacements.push(FileReplacement {
                    staged,
                    dest: app_dir.join(safe_rel),
                    expected_sha256: Some(file.sha256.clone()),
                    executable: file.executable,
                });
                full_downloaded_paths.push(file.path.clone());
            }
            PlanAction::Remove { path } => {
                let safe_rel = sanitize_relative_path(Path::new(path))
                    .ok_or_else(|| UpdateError::UnsafePath(path.clone()))?;
                removals.push(app_dir.join(safe_rel));
                removed_rel_paths.push(path.clone());
            }
        }
    }

    let _tx = apply_file_transaction(&replacements, &removals)?;

    Ok(DeltaApplyReport {
        target_version: plan.target_version.clone(),
        skipped_paths,
        delta_applied_paths,
        full_downloaded_paths,
        fallback_to_full_paths,
        removed_paths: removed_rel_paths,
        summary: plan.summary.clone(),
    })
}

/// 以不跟随符号链接且严格受限于 `max_bytes` 的方式读取本地普通文件，防止符号链接劫持与 OOM。
fn read_regular_file_bounded(path: &Path, max_bytes: usize, label: &str) -> UpdateResult<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(UpdateError::UnsafePath(format!(
            "refusing to read symlink or non-regular {label}: `{}`",
            path.display()
        )));
    }
    let file_len = meta.len();
    if file_len > max_bytes as u64 {
        return Err(UpdateError::InvalidManifest(format!(
            "{label} `{}` size {file_len} exceeds maximum allowed {max_bytes} bytes",
            path.display()
        )));
    }
    let file = File::open(path)?;
    let initial_cap = usize::try_from(file_len)
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(initial_cap);
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(UpdateError::InvalidManifest(format!(
            "{label} `{}` grew beyond maximum allowed {max_bytes} bytes while reading",
            path.display()
        )));
    }
    Ok(buf)
}

fn try_reconstruct_via_delta<S: ReleaseSource>(
    source: &S,
    local_path: &Path,
    delta: &DeltaPatch,
    target: &ManifestFile,
) -> UpdateResult<Vec<u8>> {
    if delta.algorithm != DELTA_ALGORITHM_V1 {
        return Err(UpdateError::Delta(format!(
            "unsupported delta algorithm `{}`",
            delta.algorithm
        )));
    }
    let old_bytes =
        read_regular_file_bounded(local_path, DEFAULT_MAX_OUTPUT_BYTES, "local baseline file")?;
    ChecksumVerifier::verify_bytes(&delta.target_path, &old_bytes, &delta.from_sha256)?;
    let patch_bytes = source.download_bytes(&delta.patch_url)?;
    ChecksumVerifier::verify_bytes(&delta.patch_url, &patch_bytes, &delta.patch_sha256)?;
    let reconstructed = apply_delta(&old_bytes, &patch_bytes)?;
    ChecksumVerifier::verify_bytes(&target.path, &reconstructed, &target.sha256)?;
    Ok(reconstructed)
}

fn download_and_verify_full_file<S: ReleaseSource>(
    source: &S,
    file: &ManifestFile,
) -> UpdateResult<Vec<u8>> {
    let archive_bytes = source.download_bytes(&file.archive_url)?;
    ChecksumVerifier::verify_bytes(&file.archive_url, &archive_bytes, &file.archive_sha256)?;
    let raw_bytes = match file.compression.as_str() {
        "none" => archive_bytes,
        "lz" => decompress_bytes(&archive_bytes, DEFAULT_MAX_OUTPUT_BYTES)?,
        other => {
            return Err(UpdateError::Extract(format!(
                "unsupported single-file compression `{other}` for `{}`",
                file.path
            )));
        }
    };
    ChecksumVerifier::verify_bytes(&file.path, &raw_bytes, &file.sha256)?;
    Ok(raw_bytes)
}

/// 增量发布打包选项（供 `pack-manifest` CLI 子命令与 Rust 调用方共用）。
#[derive(Debug, Clone)]
pub struct PackManifestOptions {
    /// 打包后的应用根目录。
    pub root_dir: PathBuf,
    /// 目标语义化版本号。
    pub version: String,
    /// 发布通道（如 `stable`）。
    pub channel: String,
    /// 目标平台标识（如 `linux-x64`）。
    pub platform: String,
    /// 新发布资产的基础下载 URL（不含末尾斜杠）。
    pub asset_base_url: String,
    /// 可选 RFC 3339 发布时间戳（为空时使用当前 UTC 时间）。
    pub published_at: Option<String>,
    /// 不可变组件 ID 或精确相对路径列表（命中历史清单同 SHA-256 时复用历史 URL）。
    pub immutable_components: Vec<String>,
    /// 指定参与二进制差分生成的目标相对路径或组件名（为空时默认对所有变更的非不可变文件生成差分）。
    pub delta_targets: Vec<String>,
    /// 历史版本 `update-manifest.json` 路径列表（建议按从新到旧或任意顺序传入，内部按 SemVer 降序排序）。
    pub prev_manifests: Vec<PathBuf>,
    /// 历史版本基线应用根目录列表（用于按基线 SHA-256 定位旧文件字节并生成差分补丁）。
    pub prev_dirs: Vec<PathBuf>,
    /// 差分补丁体积收益阈值（默认 `0.70`）。
    pub patch_threshold: f64,
    /// 单文件归档压缩模式（`none` 或 `lz`，默认 `none`）。
    pub compression: String,
    /// 可选全量兜底包元信息。
    pub full_package: Option<FullPackage>,
    /// 可选最低兼容启动器语义化版本号（写入 `UpdateManifest.min_launcher_version`）。
    pub min_launcher_version: Option<String>,
    /// 可选版本发布说明（写入 `UpdateManifest.release_notes`）。
    pub release_notes: Option<String>,
    /// 生成的单文件归档与差分补丁输出目录。
    pub out_dir: PathBuf,
    /// 生成的 `update-manifest.json` 输出路径。
    pub out_manifest: PathBuf,
}

impl Default for PackManifestOptions {
    fn default() -> Self {
        Self {
            root_dir: PathBuf::new(),
            version: String::new(),
            channel: String::from("stable"),
            platform: String::new(),
            asset_base_url: String::new(),
            published_at: None,
            immutable_components: Vec::new(),
            delta_targets: Vec::new(),
            prev_manifests: Vec::new(),
            prev_dirs: Vec::new(),
            patch_threshold: DEFAULT_PATCH_THRESHOLD,
            compression: String::from("none"),
            full_package: None,
            min_launcher_version: None,
            release_notes: None,
            out_dir: PathBuf::new(),
            out_manifest: PathBuf::new(),
        }
    }
}

/// 增量发布打包执行汇总。
#[derive(Debug, Clone)]
pub struct PackManifestReport {
    /// 生成并通过校验的清单对象。
    pub manifest: UpdateManifest,
    /// 清单输出路径。
    pub manifest_path: PathBuf,
    /// 跨版本复用的不可变文件数量（未重复输出资产）。
    pub reused_files: usize,
    /// 本次新产出的单文件归档数量。
    pub emitted_files: usize,
    /// 本次成功产出的二进制差分补丁数量。
    pub emitted_deltas: usize,
    /// 因超过收益阈值而自动省略的差分补丁数量。
    pub omitted_deltas: usize,
    /// 相对最近历史清单检测出的废弃文件数量。
    pub removed_files: usize,
}

/// `pack_manifest` 支持的单文件压缩模式（提前解析以消除运行时分支兜底）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackCompression {
    None,
    Lz,
}

/// 扫描应用目录并结合历史清单/基线目录生成增量清单、单文件资产与滑动窗口差分补丁。
pub fn pack_manifest(opts: &PackManifestOptions) -> UpdateResult<PackManifestReport> {
    SemVer::parse(&opts.version)?;
    if !opts.root_dir.is_dir() {
        return Err(UpdateError::InvalidManifest(format!(
            "root directory does not exist: `{}`",
            opts.root_dir.display()
        )));
    }
    if opts.asset_base_url.trim().is_empty() {
        return Err(UpdateError::InvalidManifest(String::from(
            "asset_base_url must not be empty",
        )));
    }
    let pack_compression = match opts.compression.as_str() {
        "none" => PackCompression::None,
        "lz" => PackCompression::Lz,
        other => {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported compression `{other}` (expected `none` or `lz`)"
            )));
        }
    };

    fs::create_dir_all(&opts.out_dir)?;
    if let Some(parent) = opts.out_manifest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    // 1. 加载并按语义化版本降序排列全部历史清单（拒绝软链并强制体积上限）
    let mut prev_manifests = Vec::with_capacity(opts.prev_manifests.len());
    for path in &opts.prev_manifests {
        let raw_bytes =
            read_regular_file_bounded(path, MAX_MANIFEST_JSON_BYTES, "previous manifest")?;
        let raw = String::from_utf8(raw_bytes).map_err(|err| {
            UpdateError::InvalidManifest(format!(
                "previous manifest `{}` is not valid UTF-8: {err}",
                path.display()
            ))
        })?;
        let parsed = UpdateManifest::from_json(&raw)?;
        prev_manifests.push(parsed);
    }
    prev_manifests.sort_by(|a, b| {
        let va = SemVer::parse(&a.version).ok();
        let vb = SemVer::parse(&b.version).ok();
        vb.cmp(&va)
    });

    // 构建不可变文件复用索引：按相对路径分桶，热路径查询零 String 克隆
    let mut reusable_by_path: BTreeMap<&str, Vec<&ManifestFile>> = BTreeMap::new();
    for hist in &prev_manifests {
        for f in &hist.files {
            reusable_by_path.entry(f.path.as_str()).or_default().push(f);
        }
    }

    // 构建历史基线文件内容索引：按相对路径分桶，热路径查询零 String 克隆
    let mut prev_file_index: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
    for dir in &opts.prev_dirs {
        if !dir.is_dir() {
            continue;
        }
        for (rel, full_path) in collect_files_sorted(dir)? {
            let digest = sha256_file(&full_path)?;
            let bucket = prev_file_index.entry(rel).or_default();
            if !bucket.iter().any(|(existing, _)| existing == &digest) {
                bucket.push((digest, full_path));
            }
        }
    }

    let immutable_set: BTreeSet<&str> = opts
        .immutable_components
        .iter()
        .map(String::as_str)
        .collect();
    let delta_target_set: BTreeSet<&str> = opts.delta_targets.iter().map(String::as_str).collect();
    let base_url = opts.asset_base_url.trim_end_matches('/');

    // 2. 扫描目标根目录并产出文件条目与组件声明
    let current_files = collect_files_sorted(&opts.root_dir)?;
    let mut current_paths = BTreeSet::new();
    let mut component_ids = BTreeSet::new();
    let mut files = Vec::with_capacity(current_files.len());
    let mut deltas = Vec::new();

    let mut reused_files = 0usize;
    let mut emitted_files = 0usize;
    let mut emitted_deltas = 0usize;
    let mut omitted_deltas = 0usize;

    for (rel_path, full_path) in &current_files {
        current_paths.insert(rel_path.clone());
        let component = infer_component(rel_path);
        component_ids.insert(component.clone());

        let raw_bytes =
            read_regular_file_bounded(full_path, DEFAULT_MAX_OUTPUT_BYTES, "package source file")?;
        let sha256 = sha256_hex(&raw_bytes);
        let size = raw_bytes.len() as u64;
        let executable = is_executable_file(full_path);

        let is_immutable =
            immutable_set.contains(component.as_str()) || immutable_set.contains(rel_path.as_str());

        let reused_prev = if is_immutable {
            reusable_by_path.get(rel_path.as_str()).and_then(|entries| {
                entries.iter().copied().find(|prev| {
                    prev.compression == opts.compression
                        && prev.sha256.eq_ignore_ascii_case(&sha256)
                })
            })
        } else {
            None
        };

        let (archive_url, archive_sha256, archive_size, compression, reused) =
            if let Some(prev) = reused_prev {
                reused_files += 1;
                (
                    prev.archive_url.clone(),
                    prev.archive_sha256.clone(),
                    prev.archive_size,
                    prev.compression.clone(),
                    true,
                )
            } else {
                // `none` 压缩模式直接复用原始字节与已计算摘要，消除整文件克隆与二次 SHA-256 计算
                let (archive_sha, archive_sz) = match pack_compression {
                    PackCompression::None => {
                        let asset_name = make_file_asset_name(rel_path, &sha256, &opts.compression);
                        fs::write(opts.out_dir.join(&asset_name), &raw_bytes)?;
                        (sha256.clone(), size)
                    }
                    PackCompression::Lz => {
                        let archive_bytes = compress_bytes(&raw_bytes);
                        let archive_sha = sha256_hex(&archive_bytes);
                        let archive_sz = archive_bytes.len() as u64;
                        let asset_name =
                            make_file_asset_name(rel_path, &archive_sha, &opts.compression);
                        fs::write(opts.out_dir.join(&asset_name), &archive_bytes)?;
                        (archive_sha, archive_sz)
                    }
                };
                let asset_name = make_file_asset_name(rel_path, &archive_sha, &opts.compression);
                emitted_files += 1;
                (
                    format!("{base_url}/{asset_name}"),
                    archive_sha,
                    archive_sz,
                    opts.compression.clone(),
                    false,
                )
            };

        files.push(ManifestFile {
            path: rel_path.clone(),
            sha256: sha256.clone(),
            size,
            executable,
            component: component.clone(),
            archive_url,
            archive_sha256,
            archive_size,
            compression,
        });

        // 3. 按滑动窗口历史清单与基线目录为符合条件的变更文件生成差分补丁
        let delta_eligible = if delta_target_set.is_empty() {
            !reused && !is_immutable
        } else {
            delta_target_set.contains(rel_path.as_str())
                || delta_target_set.contains(component.as_str())
        };
        if !delta_eligible {
            continue;
        }

        let mut seen_from_hashes = BTreeSet::new();
        for hist in &prev_manifests {
            let Some(prev_file) = hist.files.iter().find(|f| f.path == *rel_path) else {
                continue;
            };
            let from_sha = prev_file.sha256.to_ascii_lowercase();
            if from_sha == sha256 || !seen_from_hashes.insert(from_sha.clone()) {
                continue;
            }
            let Some(old_path) = prev_file_index
                .get(rel_path.as_str())
                .and_then(|bucket| bucket.iter().find(|(d, _)| d == &from_sha))
                .map(|(_, path)| path)
            else {
                continue;
            };
            let old_bytes =
                read_regular_file_bounded(old_path, DEFAULT_MAX_OUTPUT_BYTES, "baseline file")?;
            match generate_delta_with_threshold(
                &old_bytes,
                &raw_bytes,
                archive_size,
                opts.patch_threshold,
            )? {
                Some(patch_bytes) => {
                    let patch_sha = sha256_hex(&patch_bytes);
                    let patch_size = patch_bytes.len() as u64;
                    let patch_name = make_delta_asset_name(rel_path, &from_sha, &sha256);
                    fs::write(opts.out_dir.join(&patch_name), &patch_bytes)?;
                    deltas.push(DeltaPatch {
                        target_path: rel_path.clone(),
                        from_version: hist.version.clone(),
                        from_sha256: from_sha,
                        target_sha256: sha256.clone(),
                        algorithm: String::from(DELTA_ALGORITHM_V1),
                        patch_url: format!("{base_url}/{patch_name}"),
                        patch_sha256: patch_sha,
                        patch_size,
                    });
                    emitted_deltas += 1;
                }
                None => {
                    omitted_deltas += 1;
                }
            }
        }
    }

    // 4. 自动检测相对最近历史清单已废弃的文件列表
    let mut removed_files = Vec::new();
    if let Some(latest_prev) = prev_manifests.first() {
        for prev_file in &latest_prev.files {
            if !current_paths.contains(&prev_file.path) {
                removed_files.push(prev_file.path.clone());
            }
        }
        removed_files.sort();
    }

    let components: Vec<ComponentSpec> = component_ids
        .into_iter()
        .map(|id| ComponentSpec {
            immutable: immutable_set.contains(id.as_str()),
            id,
        })
        .collect();

    let published_at = opts
        .published_at
        .clone()
        .unwrap_or_else(current_utc_rfc3339);

    let manifest = UpdateManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        version: opts.version.clone(),
        channel: opts.channel.clone(),
        platform: opts.platform.clone(),
        published_at,
        full_package: opts.full_package.clone(),
        components,
        files,
        deltas,
        removed_files: removed_files.clone(),
        min_launcher_version: opts.min_launcher_version.clone(),
        release_notes: opts
            .release_notes
            .clone()
            .filter(|notes| !notes.trim().is_empty()),
        signature_ed25519_hex: None,
    };
    manifest.validate()?;

    fs::write(&opts.out_manifest, manifest.to_json_pretty())?;

    Ok(PackManifestReport {
        manifest,
        manifest_path: opts.out_manifest.clone(),
        reused_files,
        emitted_files,
        emitted_deltas,
        omitted_deltas,
        removed_files: removed_files.len(),
    })
}

/// 校验清单及 `assets_dir` 中存在的对应资产文件的大小与 SHA-256 完整性，返回成功校验的资产数量。
///
/// 采用 O(1) 固定内存流式哈希并严格拒绝符号链接资产与越界文件名。
pub fn verify_manifest_assets(manifest: &UpdateManifest, assets_dir: &Path) -> UpdateResult<usize> {
    manifest.validate()?;
    let mut verified = 0usize;

    for file in &manifest.files {
        if let Some(asset_name) = extract_url_basename(&file.archive_url) {
            let candidate = assets_dir.join(asset_name);
            if verify_single_asset_streaming(
                &candidate,
                asset_name,
                file.archive_size,
                &file.archive_sha256,
                "asset",
            )? {
                verified += 1;
            }
        }
    }

    for delta in &manifest.deltas {
        if let Some(asset_name) = extract_url_basename(&delta.patch_url) {
            let candidate = assets_dir.join(asset_name);
            if verify_single_asset_streaming(
                &candidate,
                asset_name,
                delta.patch_size,
                &delta.patch_sha256,
                "patch",
            )? {
                verified += 1;
            }
        }
    }

    Ok(verified)
}

/// 以流式零整文件分配方式校验单个资产文件（若不存在返回 `Ok(false)`；若为符号链接直接拒绝）。
fn verify_single_asset_streaming(
    candidate: &Path,
    asset_name: &str,
    expected_size: u64,
    expected_sha256: &str,
    kind_label: &str,
) -> UpdateResult<bool> {
    let meta = match fs::symlink_metadata(candidate) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        return Err(UpdateError::UnsafePath(format!(
            "refusing to verify symlink {kind_label} `{asset_name}`"
        )));
    }
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let (actual_sha, actual_len) = sha256_file_and_len(candidate)?;
    if actual_len != expected_size {
        return Err(UpdateError::InvalidManifest(format!(
            "{kind_label} size mismatch for `{asset_name}`: expected {expected_size}, actual {actual_len}"
        )));
    }
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if actual_sha != expected {
        return Err(UpdateError::ChecksumMismatch {
            asset: asset_name.to_string(),
            expected,
            actual: actual_sha,
        });
    }
    Ok(true)
}

fn validate_manifest_path(raw: &str) -> UpdateResult<String> {
    if !is_safe_relative_path(raw) {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    }
    let Some(sanitized) = sanitize_relative_path(Path::new(raw)) else {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    };
    let mut parts = Vec::new();
    for comp in sanitized.components() {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    Ok(parts.join("/"))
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

fn required_bool(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<bool> {
    map.get(key)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("missing field `{key}`")))?
        .as_bool()
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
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

fn collect_files_sorted(root: &Path) -> UpdateResult<Vec<(String, PathBuf)>> {
    let mut results = Vec::new();
    walk_dir(root, root, &mut results)?;
    results.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(results)
}

fn walk_dir(root: &Path, current: &Path, out: &mut Vec<(String, PathBuf)>) -> UpdateResult<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk_dir(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|err| UpdateError::InvalidManifest(err.to_string()))?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_str, path));
        }
    }
    Ok(())
}

fn infer_component(rel_path: &str) -> String {
    match rel_path.split_once('/') {
        Some((top, _)) if !top.is_empty() => top.to_string(),
        _ => String::from("app"),
    }
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("bat"))
    }
}

fn sanitize_asset_stem(rel_path: &str) -> String {
    rel_path
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn make_file_asset_name(rel_path: &str, sha256: &str, compression: &str) -> String {
    let stem = sanitize_asset_stem(rel_path);
    let short_hash = &sha256[..12.min(sha256.len())];
    match compression {
        "lz" => format!("file-{stem}-{short_hash}.pjlz"),
        _ => format!("file-{stem}-{short_hash}.bin"),
    }
}

fn make_delta_asset_name(rel_path: &str, from_sha: &str, target_sha: &str) -> String {
    let stem = sanitize_asset_stem(rel_path);
    let f = &from_sha[..8.min(from_sha.len())];
    let t = &target_sha[..8.min(target_sha.len())];
    format!("delta-{stem}-{f}-to-{t}.pjdelta")
}

fn extract_url_basename(url: &str) -> Option<&str> {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let name = clean.rsplit('/').next()?;
    if name.is_empty() || name.contains('\\') || !is_safe_relative_path(name) {
        None
    } else {
        Some(name)
    }
}

/// 使用标准库 `SystemTime` 生成零依赖 RFC 3339 UTC 时间戳（Howard Hinnant 历法转换算法）。
#[must_use]
pub fn current_utc_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SAMPLE_SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SAMPLE_SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn sample_file(path: &str) -> ManifestFile {
        ManifestFile {
            path: path.to_string(),
            sha256: String::from(SAMPLE_SHA_A),
            size: 1024,
            executable: false,
            component: String::from("app"),
            archive_url: format!("https://example.invalid/assets/{path}.bin"),
            archive_sha256: String::from(SAMPLE_SHA_A),
            archive_size: 1024,
            compression: String::from("none"),
        }
    }

    fn sample_delta(target_path: &str, idx: usize) -> DeltaPatch {
        DeltaPatch {
            target_path: target_path.to_string(),
            from_version: format!("0.1.{idx}"),
            from_sha256: String::from(SAMPLE_SHA_B),
            target_sha256: String::from(SAMPLE_SHA_A),
            algorithm: String::from(DELTA_ALGORITHM_V1),
            patch_url: format!("https://example.invalid/deltas/patch-{idx}.pjdelta"),
            patch_sha256: String::from(SAMPLE_SHA_C),
            patch_size: 128,
        }
    }

    fn sample_manifest(files: Vec<ManifestFile>, deltas: Vec<DeltaPatch>) -> UpdateManifest {
        UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("1.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x64"),
            published_at: String::from("2026-12-24T00:00:00Z"),
            full_package: None,
            components: Vec::new(),
            files,
            deltas,
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        }
    }

    #[test]
    fn from_json_rejects_excessive_files_array_before_entry_deserialization() {
        // 构造体积远低于 16 MiB 但 files 条目数超出 MAX_MANIFEST_FILES 的恶意清单 JSON
        let mut json = String::from(
            r#"{"schema_version":1,"version":"1.0.0","channel":"stable","platform":"linux-x64","published_at":"2026-12-24T00:00:00Z","files":["#,
        );
        for i in 0..=MAX_MANIFEST_FILES {
            if i > 0 {
                json.push(',');
            }
            json.push_str("{}");
        }
        json.push_str("]}");
        assert!(json.len() < MAX_MANIFEST_JSON_BYTES);

        let err = UpdateManifest::from_json(&json)
            .expect_err("must reject files array exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest files count")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn from_json_rejects_oversized_raw_json_before_parsing() {
        let oversized = " ".repeat(MAX_MANIFEST_JSON_BYTES + 1);
        let err = UpdateManifest::from_json(&oversized)
            .expect_err("must reject raw JSON exceeding MAX_MANIFEST_JSON_BYTES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest JSON size")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn validate_enforces_max_manifest_files_removed_files_and_components() {
        // 1. 恰好等于上限的文件条目数应校验通过
        let exact_files: Vec<ManifestFile> = (0..MAX_MANIFEST_FILES)
            .map(|i| sample_file(&format!("assets/file-{i}.bin")))
            .collect();
        let valid_manifest = sample_manifest(exact_files, Vec::new());
        valid_manifest
            .validate()
            .expect("manifest at exact MAX_MANIFEST_FILES limit must pass");

        // 2. 超出 MAX_MANIFEST_FILES 的 files 必须被拒绝
        let mut too_many_files = valid_manifest;
        too_many_files
            .files
            .push(sample_file("assets/file-overflow.bin"));
        let err = too_many_files
            .validate()
            .expect_err("must reject files exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest files count")),
            "unexpected error: {err:?}"
        );

        // 3. 超出 MAX_MANIFEST_FILES 的 removed_files 必须被拒绝
        let mut too_many_removed = sample_manifest(vec![sample_file("app/main.bin")], Vec::new());
        too_many_removed.removed_files = (0..=MAX_MANIFEST_FILES)
            .map(|i| format!("legacy/old-{i}.bin"))
            .collect();
        let err = too_many_removed
            .validate()
            .expect_err("must reject removed_files exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest removed_files count")),
            "unexpected error: {err:?}"
        );

        // 4. 超出 MAX_MANIFEST_FILES 的 components 必须被拒绝
        let mut too_many_components =
            sample_manifest(vec![sample_file("app/main.bin")], Vec::new());
        too_many_components.components = (0..=MAX_MANIFEST_FILES)
            .map(|i| ComponentSpec {
                id: format!("comp-{i}"),
                immutable: false,
            })
            .collect();
        let err = too_many_components
            .validate()
            .expect_err("must reject components exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest components count")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn validate_and_from_json_enforce_max_deltas_per_file() {
        // 1. 单文件恰好包含 MAX_DELTAS_PER_FILE 条差分补丁应可通过校验与 JSON 往返
        let exact_deltas: Vec<DeltaPatch> = (0..MAX_DELTAS_PER_FILE)
            .map(|i| sample_delta("bin/app", i))
            .collect();
        let valid_manifest = sample_manifest(vec![sample_file("bin/app")], exact_deltas);
        valid_manifest
            .validate()
            .expect("exact MAX_DELTAS_PER_FILE must pass");
        let reparsed = UpdateManifest::from_json(&valid_manifest.to_json_pretty())
            .expect("from_json at exact MAX_DELTAS_PER_FILE must pass");
        assert_eq!(reparsed.deltas.len(), MAX_DELTAS_PER_FILE);

        // 2. 单文件包含 MAX_DELTAS_PER_FILE + 1 条差分补丁：validate 与 from_json 均须拒绝
        let mut single_file_overflow = valid_manifest;
        single_file_overflow
            .deltas
            .push(sample_delta("bin/app", MAX_DELTAS_PER_FILE));
        let err = single_file_overflow
            .validate()
            .expect_err("must reject single-file delta overflow");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("exceeds safety limit")),
            "unexpected error: {err:?}"
        );
        let err = UpdateManifest::from_json(&single_file_overflow.to_json_pretty())
            .expect_err("from_json must reject single-file delta overflow");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("exceeds safety limit")),
            "unexpected error: {err:?}"
        );

        // 3. 多文件偏斜场景：总 deltas 数低于总配额（65 <= 128），但单文件超过 MAX_DELTAS_PER_FILE，
        // 必须由单文件计数上限精准拦截
        let skewed_deltas: Vec<DeltaPatch> = (0..=MAX_DELTAS_PER_FILE)
            .map(|i| sample_delta("bin/app", i))
            .collect();
        let skewed_manifest = sample_manifest(
            vec![sample_file("bin/app"), sample_file("bin/helper")],
            skewed_deltas,
        );
        let err = skewed_manifest
            .validate()
            .expect_err("must reject per-file delta overflow in multi-file manifest");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("delta count for `bin/app` exceeds safety limit")),
            "unexpected error: {err:?}"
        );
        let err = UpdateManifest::from_json(&skewed_manifest.to_json_pretty())
            .expect_err("from_json must reject per-file delta overflow in multi-file manifest");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("delta count for `bin/app` exceeds safety limit")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn extract_url_basename_rejects_traversal_and_reserved_names() {
        assert_eq!(
            extract_url_basename("https://example.com/releases/app.bin?sig=abc#top"),
            Some("app.bin")
        );
        assert_eq!(extract_url_basename("https://example.com/.."), None);
        assert_eq!(extract_url_basename("https://example.com/CON.txt"), None);
        assert_eq!(
            extract_url_basename("https://example.com/sub\\..\\evil"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_manifest_assets_uses_streaming_check_and_rejects_symlink_asset() {
        use std::os::unix::fs::symlink;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "unbound_manifest_verify_stream_{}_{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let payload = b"streaming-verified-asset-payload";
        let digest = sha256_hex(payload);
        let asset_name = "app-v1.bin";
        let asset_path = root.join(asset_name);
        fs::write(&asset_path, payload).unwrap();

        let manifest = UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("1.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x64"),
            published_at: String::from("2026-12-24T00:00:00Z"),
            full_package: None,
            components: vec![ComponentSpec {
                id: String::from("bin"),
                immutable: false,
            }],
            files: vec![ManifestFile {
                path: String::from("bin/app"),
                sha256: digest.clone(),
                size: payload.len() as u64,
                executable: true,
                component: String::from("bin"),
                archive_url: format!("https://example.com/{asset_name}"),
                archive_sha256: digest,
                archive_size: payload.len() as u64,
                compression: String::from("none"),
            }],
            deltas: Vec::new(),
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        };

        assert_eq!(verify_manifest_assets(&manifest, &root).unwrap(), 1);

        // 将资产替换为符号链接后必须被拒绝
        let outside = root.join("outside.bin");
        fs::write(&outside, payload).unwrap();
        fs::remove_file(&asset_path).unwrap();
        symlink(&outside, &asset_path).unwrap();

        let err = verify_manifest_assets(&manifest, &root).unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath for symlink asset, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
