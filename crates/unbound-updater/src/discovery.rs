//! 多途径弹性版本发现、仲裁防回放与目标平台资产就绪校验模块。
//!
//! 协同执行三条发现路径：
//! 1. **静态通道索引并发竞速择优**（`channel_index_urls` + 仓库默认固定资产
//!    `https://github.com/{repo}/releases/download/channel-index/update-channels.json`，
//!    自动走镜像池 + 直连，强制 Ed25519 验签）：首条合法结果到达后在短聚合窗口内按最高
//!    `sequence` / `SemVer` 择优，并通过本地持久化高水位线（按 `repo` 隔离）拒绝回放降级；
//! 2. **`Stable` 通道最新平台清单与 GitHub Releases API 并发竞速**：
//!    - 途径 2：经镜像池 + 原站并发竞速拉取
//!      `https://github.com/{repo}/releases/latest/download/update-manifest-{platform}.json`
//!      （配置验签器时强制 Ed25519 验签）；
//!    - 途径 3：经镜像池 + 原站并发竞速查询
//!      `https://api.github.com/repos/{repo}/releases?per_page=20`（带 `ETag` 缓存且异常/HTML/非法响应绝不写入缓存）；
//!    - 两条路径并发执行，首个返回合法结果的途径立即胜出并取消慢路径，避免直连单点故障阻塞检查更新。
//!
//! 404 精确语义：仅在已确认目标版本存在但当前平台清单尚未就绪（发版窗口期）时静默返回
//! `Ok(None)`；发现端点本身 404 或全部发现源均失败时返回结构化错误（区分 404 / 403·429 限流 /
//! 疑似劫持 / 离线）。

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use reqwest::header::{ACCEPT, HeaderName, HeaderValue, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};
use unbound_updater_core::{
    CHANNEL_INDEX_FILENAME, ChannelEntry, ChannelIndex, ManifestSignatureVerifier, ReleaseAsset,
    ReleaseChannel, ReleaseMetadata, SemVer, UpdateError, UpdateManifest, VersionPolicy,
    parse_and_verify_channel_index, parse_github_releases_json,
};

use crate::error::{UpdaterError, UpdaterResult};
use crate::network::profile::write_file_atomic_private;
use crate::network::transport::{ExpectedContentKind, MirrorHttpClient, MirrorRequestOptions};

/// GitHub Releases API 单页拉取数量上限。
pub const GITHUB_RELEASES_API_PER_PAGE: usize = 20;

/// 默认静态通道索引固定 Release Tag。
pub const DEFAULT_CHANNEL_INDEX_TAG: &str = "channel-index";

/// 首条合法静态通道索引到达后的默认短聚合等待窗口（毫秒）。
pub const DEFAULT_DISCOVERY_AGGREGATION_WINDOW_MS: u64 = 300;

/// 本地持久化发现高水位线默认文件名（落盘于 `updates_dir`）。
pub const DISCOVERY_HIGH_WATER_MARK_FILE_NAME: &str = "discovery-high-water.json";

/// 本地持久化 ETag 发现缓存默认文件名（落盘于 `updates_dir`）。
pub const DISCOVERY_ETAG_CACHE_FILE_NAME: &str = "discovery-etag-cache.json";

/// 内存与持久化 ETag 缓存最大 URL 条目数。
pub const MAX_ETAG_CACHE_ENTRIES: usize = 64;

/// 单个 ETag 请求头值最大字节长度。
pub const MAX_ETAG_VALUE_BYTES: usize = 512;

/// 单个 ETag 缓存条目允许保存的最大发布版本数。
pub const MAX_ETAG_CACHE_RELEASES_PER_ENTRY: usize = 100;

/// 持久化 ETag 缓存文件读写体积硬上限（512 KiB）。
pub const MAX_ETAG_CACHE_FILE_BYTES: usize = 512 * 1024;

/// 持久化发现高水位线文件读写体积硬上限（256 KiB）。
pub const MAX_HIGH_WATER_STORE_BYTES: usize = 256 * 1024;

/// 持久化发现高水位线最大仓库条目数。
pub const MAX_HIGH_WATER_STORE_REPOS: usize = 1024;

/// 发现端点单次 HTTP 响应体最大允许字节数（4 MiB）。
pub const MAX_DISCOVERY_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// 缓存键 URL 最大字节长度。
const MAX_CACHE_URL_BYTES: usize = 2048;

/// 仓库标识最大字节长度。
const MAX_REPO_KEY_BYTES: usize = 256;

/// 高水位线存储 Schema 版本号。
const HIGH_WATER_STORE_SCHEMA_VERSION: u32 = 1;

/// 持久化 ETag 缓存 Schema 版本号。
const ETAG_CACHE_STORE_SCHEMA_VERSION: u32 = 1;

/// 构造 GitHub Releases 列表 API URL（`per_page=20`）。
#[must_use]
pub fn github_releases_api_url(repo: &str) -> String {
    let normalized = repo.trim().trim_matches('/');
    format!(
        "https://api.github.com/repos/{normalized}/releases?per_page={GITHUB_RELEASES_API_PER_PAGE}"
    )
}

/// 构造目标平台增量更新清单资产文件名（`update-manifest-{target_platform}.json`）。
#[must_use]
pub fn platform_manifest_asset_name(target_platform: &str) -> String {
    format!("update-manifest-{target_platform}.json")
}

/// 构造指定 Tag 的 GitHub Release 资产下载基址（不含末尾斜杠）。
#[must_use]
pub fn github_release_download_base_url(repo: &str, tag: &str) -> String {
    let normalized = repo.trim().trim_matches('/');
    format!("https://github.com/{normalized}/releases/download/{tag}")
}

/// 构造仓库默认固定静态通道索引资产 URL（天然复用内置下载镜像池）。
#[must_use]
pub fn github_default_channel_index_url(repo: &str) -> String {
    let normalized = repo.trim().trim_matches('/');
    format!(
        "https://github.com/{normalized}/releases/download/{DEFAULT_CHANNEL_INDEX_TAG}/{CHANNEL_INDEX_FILENAME}"
    )
}

/// 构造 `Stable` 通道无 API 兜底的最新平台清单资产 URL（走镜像池 + 强制验签）。
#[must_use]
pub fn github_latest_platform_manifest_url(repo: &str, target_platform: &str) -> String {
    let normalized = repo.trim().trim_matches('/');
    let asset = platform_manifest_asset_name(target_platform);
    format!("https://github.com/{normalized}/releases/latest/download/{asset}")
}

/// 校验缓存文件目标路径不含空字节、控制字符或 `..` 穿越段。
fn validate_cache_path_syntax(path: &Path) -> UpdaterResult<()> {
    if path.as_os_str().is_empty() {
        return Err(UpdaterError::InvalidConfig(String::from(
            "discovery cache path must not be empty",
        )));
    }
    let lossy = path.to_string_lossy();
    if lossy.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(UpdaterError::InvalidConfig(String::from(
            "discovery cache path contains NUL or control characters",
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(UpdaterError::InvalidConfig(String::from(
            "discovery cache path must not contain parent directory traversal (`..`)",
        )));
    }
    Ok(())
}

/// 校验并执行不跟随符号链接的有界普通文件 UTF-8 读取（不存在返回 `Ok(None)`）。
fn read_bounded_regular_file_utf8(path: &Path, max_bytes: usize) -> UpdaterResult<Option<String>> {
    validate_cache_path_syntax(path)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(UpdaterError::Io(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(UpdaterError::InvalidConfig(format!(
            "refusing to read symlink discovery file `{}`",
            path.display()
        )));
    }
    if !meta.file_type().is_file() {
        return Err(UpdaterError::InvalidConfig(format!(
            "discovery state path is not a regular file: `{}`",
            path.display()
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(UpdaterError::InvalidConfig(format!(
            "discovery state file `{}` exceeds maximum allowed size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        )));
    }

    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(UpdaterError::Io(err)),
    };
    let open_meta = file.metadata()?;
    if !open_meta.file_type().is_file() {
        return Err(UpdaterError::InvalidConfig(format!(
            "opened discovery state path is not a regular file: `{}`",
            path.display()
        )));
    }

    let cap = usize::try_from(meta.len())
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(UpdaterError::InvalidConfig(format!(
            "discovery state file `{}` exceeded maximum allowed size ({max_bytes} bytes)",
            path.display()
        )));
    }
    String::from_utf8(buf).map(Some).map_err(|err| {
        UpdaterError::InvalidConfig(format!(
            "discovery state file `{}` is not valid UTF-8: {err}",
            path.display()
        ))
    })
}

/// 拒绝符号链接父目录或目标文件并校验写入体积上限后原子落盘。
fn write_file_atomic_no_follow(path: &Path, content: &[u8], max_bytes: usize) -> UpdaterResult<()> {
    validate_cache_path_syntax(path)?;
    if content.len() > max_bytes {
        return Err(UpdaterError::InvalidConfig(format!(
            "serialized discovery state for `{}` exceeds maximum size ({} > {max_bytes} bytes)",
            path.display(),
            content.len()
        )));
    }
    let parent = path.parent().ok_or_else(|| {
        UpdaterError::InvalidConfig(format!(
            "cannot resolve parent directory for `{}`",
            path.display()
        ))
    })?;
    if !parent.as_os_str().is_empty() {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(UpdaterError::InvalidConfig(format!(
                        "refusing to write discovery state through symlink directory `{}`",
                        parent.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(UpdaterError::InvalidConfig(format!(
                        "discovery state parent path is not a directory: `{}`",
                        parent.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(UpdaterError::Io(err)),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "refusing to overwrite symlink discovery file `{}`",
                    path.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "refusing to overwrite non-regular discovery file `{}`",
                    path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(UpdaterError::Io(err)),
    }
    write_file_atomic_private(path, content)
}

/// 校验 HTTP 发现响应体字节数未超过硬上限，避免畸形超大响应导致内存膨胀。
fn ensure_bounded_discovery_body(bytes: &[u8], label: &str) -> UpdaterResult<()> {
    if bytes.len() > MAX_DISCOVERY_RESPONSE_BYTES {
        return Err(UpdaterError::CoreUpdate(UpdateError::InvalidManifest(
            format!(
                "{label} response exceeds maximum allowed size ({} > {MAX_DISCOVERY_RESPONSE_BYTES} bytes)",
                bytes.len()
            ),
        )));
    }
    Ok(())
}

/// 校验待缓存的 API URL 键是否合法且长度受限。
fn is_valid_cache_url(api_url: &str) -> bool {
    let trimmed = api_url.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_CACHE_URL_BYTES
        && !trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
}

/// 规范化并校验 HTTP `ETag` 值，拒绝空串、超长值或含控制字符的畸形头。
fn sanitize_etag_value(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ETAG_VALUE_BYTES {
        return None;
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return None;
    }
    HeaderValue::from_str(trimmed).ok()?;
    Some(trimmed)
}

/// 版本发现命中的来源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiscoverySource {
    /// 签名的统一静态通道索引（`update-channels.json`）。
    ChannelIndex,
    /// `Stable` 通道无 API 路径：经镜像池与直连并发拉取的最新平台清单（有验签器时严格 Fail-Closed 验签）。
    LatestPlatformManifest,
    /// GitHub Releases REST API（镜像池 + 直连并发竞速 + ETag 缓存）。
    #[default]
    GitHubApi,
}

/// 经通道筛选且通过目标平台清单资产真实存在校验的发现结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRelease {
    /// 规范化后的 Git Tag（如 `v1.2.0`、`v1.3.0-rc.1`）。
    pub tag: String,
    /// 解析后的语义化版本号。
    pub version: SemVer,
    /// 是否为预发布版本。
    pub prerelease: bool,
    /// 该 Tag 对应的 GitHub Release 资产下载基址（`https://github.com/{repo}/releases/download/{tag}`）。
    pub asset_base_url: String,
    /// 该 Tag 对应的发布详情页 URL。
    pub release_url: String,
    /// 目标平台清单资产文件名（`update-manifest-{target_platform}.json`）。
    pub manifest_asset_name: String,
    /// 目标平台清单完整下载 URL。
    pub manifest_url: String,
    /// 本次结果是否命中 `ETag` / `HTTP 304` 缓存。
    pub from_etag_cache: bool,
    /// 本次结果命中的发现来源类型。
    pub source: DiscoverySource,
    /// 若来自静态通道索引，记录其通过验签的 `sequence` 单调序号。
    pub index_sequence: Option<u64>,
    /// 若来自静态通道索引且声明了清单摘要，记录预期 SHA-256。
    pub manifest_sha256: Option<String>,
    /// 可选版本发布说明（来自 GitHub Release `body` 或清单 `release_notes`）。
    pub release_notes: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedReleasesEntry {
    etag: Arc<str>,
    releases: Arc<[ReleaseMetadata]>,
    last_used_seq: u64,
}

#[derive(Debug, Default)]
struct ReleaseDiscoveryCacheInner {
    entries: HashMap<String, CachedReleasesEntry>,
    access_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedReleaseMetadata {
    tag: String,
    version: String,
    draft: bool,
    prerelease: bool,
    release_url: String,
    download_base_url: String,
    #[serde(default)]
    assets: Vec<PersistedReleaseAsset>,
    #[serde(default)]
    release_notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedCachedEntry {
    etag: String,
    #[serde(default)]
    releases: Vec<PersistedReleaseMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedEtagCachePayload {
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, PersistedCachedEntry>,
}

impl PersistedReleaseMetadata {
    fn from_metadata(meta: &ReleaseMetadata) -> Self {
        Self {
            tag: meta.tag.clone(),
            version: meta.version.to_string(),
            draft: meta.draft,
            prerelease: meta.prerelease,
            release_url: meta.release_url.clone(),
            download_base_url: meta.download_base_url.clone(),
            assets: meta
                .assets
                .iter()
                .map(|a| PersistedReleaseAsset {
                    name: a.name.clone(),
                    browser_download_url: a.browser_download_url.clone(),
                    size: a.size,
                })
                .collect(),
            release_notes: meta.release_notes.clone(),
        }
    }

    fn into_metadata(self) -> Option<ReleaseMetadata> {
        let version = SemVer::parse(&self.version).ok()?;
        Some(ReleaseMetadata {
            tag: self.tag,
            version,
            draft: self.draft,
            prerelease: self.prerelease,
            release_url: self.release_url,
            download_base_url: self.download_base_url,
            assets: self
                .assets
                .into_iter()
                .map(|a| ReleaseAsset::new(a.name, a.browser_download_url, a.size))
                .collect(),
            release_notes: self.release_notes.filter(|notes| !notes.trim().is_empty()),
        })
    }
}

/// 进程内（及可选原子持久化）GitHub Releases API `ETag` 缓存，配合 `If-None-Match` 降低未认证限流风险。
///
/// 具备条目数与体积上限、畸形/超大缓存文件静默回退为空缓存、以及变更感知原子落盘能力。
#[derive(Debug, Default)]
pub struct ReleaseDiscoveryCache {
    inner: Mutex<ReleaseDiscoveryCacheInner>,
    backing_path: Option<PathBuf>,
}

impl ReleaseDiscoveryCache {
    /// 创建空的纯内存发现缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 从指定路径加载有界持久化 ETag 缓存并绑定后续变更的自动原子落盘；
    /// 若缓存缺失、超限、为符号链接或内容畸形，则安全回退为空缓存而不阻断更新发现。
    #[must_use]
    pub fn with_backing_path(path: PathBuf) -> Self {
        let loaded = Self::load_entries_best_effort(&path);
        Self {
            inner: Mutex::new(loaded),
            backing_path: Some(path),
        }
    }

    /// 在指定更新工作目录（`updates_dir`）下构造带持久化落盘的默认 ETag 发现缓存。
    #[must_use]
    pub fn in_updates_dir(updates_dir: &Path) -> Self {
        Self::with_backing_path(updates_dir.join(DISCOVERY_ETAG_CACHE_FILE_NAME))
    }

    /// 从指定路径一次性加载有界 ETag 缓存到纯内存实例（缺失或畸形时安全回退为空缓存）。
    #[must_use]
    pub fn load_from_path(path: &Path) -> Self {
        Self {
            inner: Mutex::new(Self::load_entries_best_effort(path)),
            backing_path: None,
        }
    }

    /// 将当前缓存快照以有界体积与原子不跟随符号链接方式落盘到指定路径。
    pub fn persist_to_path(&self, path: &Path) -> UpdaterResult<()> {
        let payload = self.build_persisted_payload();
        let json = serde_json::to_vec(&payload).map_err(|err| {
            UpdaterError::InvalidConfig(format!("failed to serialize discovery ETag cache: {err}"))
        })?;
        write_file_atomic_no_follow(path, &json, MAX_ETAG_CACHE_FILE_BYTES)
    }

    fn load_entries_best_effort(path: &Path) -> ReleaseDiscoveryCacheInner {
        let Ok(Some(raw)) = read_bounded_regular_file_utf8(path, MAX_ETAG_CACHE_FILE_BYTES) else {
            return ReleaseDiscoveryCacheInner::default();
        };
        let Ok(payload) = serde_json::from_str::<PersistedEtagCachePayload>(&raw) else {
            return ReleaseDiscoveryCacheInner::default();
        };
        if payload.schema_version != ETAG_CACHE_STORE_SCHEMA_VERSION {
            return ReleaseDiscoveryCacheInner::default();
        }

        let mut inner = ReleaseDiscoveryCacheInner::default();
        for (api_url, persisted) in payload.entries {
            if inner.entries.len() >= MAX_ETAG_CACHE_ENTRIES {
                break;
            }
            if !is_valid_cache_url(&api_url)
                || persisted.releases.len() > MAX_ETAG_CACHE_RELEASES_PER_ENTRY
            {
                continue;
            }
            let Some(clean_etag) = sanitize_etag_value(&persisted.etag) else {
                continue;
            };
            let mut parsed_releases = Vec::with_capacity(persisted.releases.len());
            let mut all_valid = true;
            for item in persisted.releases {
                if let Some(meta) = item.into_metadata() {
                    parsed_releases.push(meta);
                } else {
                    all_valid = false;
                    break;
                }
            }
            if !all_valid {
                continue;
            }
            inner.access_seq = inner.access_seq.saturating_add(1);
            inner.entries.insert(
                api_url,
                CachedReleasesEntry {
                    etag: Arc::from(clean_etag),
                    releases: Arc::from(parsed_releases),
                    last_used_seq: inner.access_seq,
                },
            );
        }
        inner
    }

    fn build_persisted_payload(&self) -> PersistedEtagCachePayload {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries = BTreeMap::new();
        for (url, entry) in &guard.entries {
            entries.insert(
                url.clone(),
                PersistedCachedEntry {
                    etag: entry.etag.to_string(),
                    releases: entry
                        .releases
                        .iter()
                        .map(PersistedReleaseMetadata::from_metadata)
                        .collect(),
                },
            );
        }
        PersistedEtagCachePayload {
            schema_version: ETAG_CACHE_STORE_SCHEMA_VERSION,
            entries,
        }
    }

    /// 读取指定 API URL 已缓存的 `ETag` 与共享发布列表快照（零深拷贝，仅递增引用计数）。
    fn get(&self, api_url: &str) -> Option<CachedReleasesEntry> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.access_seq = guard.access_seq.saturating_add(1);
        let seq = guard.access_seq;
        let entry = guard.entries.get_mut(api_url)?;
        entry.last_used_seq = seq;
        Some(entry.clone())
    }

    /// 写入或刷新指定 API URL 的 `ETag` 与发布列表缓存；自动校验边界并在内容未变时跳过磁盘写盘。
    fn insert(&self, api_url: &str, etag: &str, releases: Arc<[ReleaseMetadata]>) {
        if !is_valid_cache_url(api_url) || releases.len() > MAX_ETAG_CACHE_RELEASES_PER_ENTRY {
            return;
        }
        let Some(clean_etag) = sanitize_etag_value(etag) else {
            return;
        };

        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.access_seq = guard.access_seq.saturating_add(1);
            let seq = guard.access_seq;

            if let Some(existing) = guard.entries.get_mut(api_url) {
                existing.last_used_seq = seq;
                if existing.etag.as_ref() == clean_etag
                    && existing.releases.as_ref() == releases.as_ref()
                {
                    // 缓存内容完全一致，避免无效磁盘 I/O 与重复分配。
                    return;
                }
                existing.etag = Arc::from(clean_etag);
                existing.releases = releases;
            } else {
                if guard.entries.len() >= MAX_ETAG_CACHE_ENTRIES
                    && let Some(evict_key) = guard
                        .entries
                        .iter()
                        .min_by_key(|(_, v)| v.last_used_seq)
                        .map(|(k, _)| k.clone())
                {
                    guard.entries.remove(&evict_key);
                }
                guard.entries.insert(
                    api_url.to_string(),
                    CachedReleasesEntry {
                        etag: Arc::from(clean_etag),
                        releases,
                        last_used_seq: seq,
                    },
                );
            }
        }

        if let Some(ref path) = self.backing_path {
            // 持久化缓存为性能优化层，落盘失败绝不阻断主发现流程。
            let _ = self.persist_to_path(path);
        }
    }

    /// 清空全部缓存条目（若绑定持久化路径且原缓存非空，则同步原子写空快照）。
    pub fn clear(&self) {
        let was_non_empty = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let non_empty = !guard.entries.is_empty();
            guard.entries.clear();
            non_empty
        };
        if was_non_empty && let Some(ref path) = self.backing_path {
            let _ = self.persist_to_path(path);
        }
    }

    /// 返回当前已缓存的 API URL 数量。
    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.entries.len()
    }

    /// 判断缓存是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 获取进程级共享 GitHub Releases `ETag` 发现缓存。
#[must_use]
pub fn shared_release_discovery_cache() -> &'static ReleaseDiscoveryCache {
    static CACHE: OnceLock<ReleaseDiscoveryCache> = OnceLock::new();
    CACHE.get_or_init(ReleaseDiscoveryCache::default)
}

/// 从已解析的 GitHub Releases 列表中按通道策略与目标平台清单资产存在性筛选最高版本。
///
/// 规则：
/// - 始终跳过 `draft == true` 的发布；
/// - [`ReleaseChannel::Stable`] 仅接受正式版（`!prerelease && !version.is_prerelease()`）；
/// - [`ReleaseChannel::Preview`] 同时接受正式版与预发布版，按 SemVer 取最高者；
/// - 仅接受 `assets` 中真实包含 `update-manifest-{target_platform}.json` 的发布；
/// - 若提供 `current_version`，仅当最高资产就绪版本严格高于 `current_version` 时返回 `Some`，
///   否则返回 `Ok(None)`（由调用方静默视为 `UpToDate`，绝不报错）。
pub fn select_ready_release_for_platform(
    repo: &str,
    releases: &[ReleaseMetadata],
    channel: ReleaseChannel,
    target_platform: &str,
    current_version: Option<&str>,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    let current_semver = match current_version {
        Some(raw) => Some(SemVer::parse(raw)?),
        None => None,
    };
    let policy = VersionPolicy {
        channel,
        allow_downgrade: false,
        allow_reinstall: false,
    };
    let manifest_asset_name = platform_manifest_asset_name(target_platform);
    let required = [manifest_asset_name.as_str()];

    let Some(selected) = policy.select_latest_with_assets(releases, &required) else {
        return Ok(None);
    };
    if let Some(ref current) = current_semver
        && !policy.should_update(current, &selected.version)
    {
        return Ok(None);
    }

    let asset_base_url = github_release_download_base_url(repo, &selected.tag);
    let manifest_url = format!("{asset_base_url}/{manifest_asset_name}");
    Ok(Some(DiscoveredRelease {
        tag: selected.tag.clone(),
        version: selected.version.clone(),
        prerelease: selected.prerelease,
        asset_base_url,
        release_url: selected.release_url.clone(),
        manifest_asset_name,
        manifest_url,
        from_etag_cache: false,
        source: DiscoverySource::GitHubApi,
        index_sequence: None,
        manifest_sha256: None,
        release_notes: selected.release_notes.clone(),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                ino: meta.ino(),
                ctime_nsec: meta.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }
}

#[derive(Debug, Default)]
struct HighWaterStoreCache {
    stamp: Option<FileStamp>,
    payload: Option<HighWaterStorePayload>,
}

/// 持久化在本地的发现高水位线存储（按规范化仓库标识严格隔离）。
///
/// 用于在多源静态通道索引竞速中拒绝陈旧但签名合法的回放响应（freeze attack）；
/// 文件损坏、超限或被替换为符号链接时严格 Fail-Closed，如需主动重置须显式调用
/// [`Self::reset_repo`] 或 [`Self::reset_all`]。内置文件指纹写通缓存，避免热路径重复磁盘读取与解析。
#[derive(Debug)]
pub struct DiscoveryHighWaterStore {
    path: PathBuf,
    state: Mutex<HighWaterStoreCache>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HighWaterStorePayload {
    schema_version: u32,
    #[serde(default)]
    repos: BTreeMap<String, u64>,
}

impl DiscoveryHighWaterStore {
    /// 使用指定文件路径构造高水位线存储。
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(HighWaterStoreCache::default()),
        }
    }

    /// 在指定更新工作目录（`updates_dir`）下构造默认高水位线存储。
    #[must_use]
    pub fn in_updates_dir(updates_dir: &Path) -> Self {
        Self::new(updates_dir.join(DISCOVERY_HIGH_WATER_MARK_FILE_NAME))
    }

    /// 返回底层持久化文件路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 查询指定仓库已记录的最高 `sequence`（不存在时返回 `Ok(None)`）。
    pub fn get(&self, repo: &str) -> UpdaterResult<Option<u64>> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let payload = self.load_locked(&mut guard)?;
        let key = normalize_repo_key_cow(repo);
        Ok(payload.repos.get(key.as_ref()).copied())
    }

    /// 校验并推进指定仓库的 `sequence` 高水位线；若 `sequence` 低于已见高水位线则拒绝回放。
    pub fn record_or_reject_replay(&self, repo: &str, sequence: u64) -> UpdaterResult<u64> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = normalize_repo_key_cow(repo);
        if key.is_empty() || key.len() > MAX_REPO_KEY_BYTES {
            return Err(UpdaterError::InvalidConfig(format!(
                "invalid discovery high-water repo key `{}`",
                repo.trim()
            )));
        }
        let payload = self.load_locked(&mut guard)?;
        if let Some(&seen) = payload.repos.get(key.as_ref()) {
            if sequence < seen {
                return Err(UpdaterError::CoreUpdate(UpdateError::Signature(format!(
                    "channel index replay rollback rejected for `{key}`: high-water sequence is {seen}, received {sequence}"
                ))));
            }
            if sequence == seen {
                return Ok(seen);
            }
        }
        if !payload.repos.contains_key(key.as_ref())
            && payload.repos.len() >= MAX_HIGH_WATER_STORE_REPOS
        {
            return Err(UpdaterError::InvalidConfig(format!(
                "discovery high-water store reached maximum repository entries ({MAX_HIGH_WATER_STORE_REPOS})"
            )));
        }
        let mut updated = payload.clone();
        updated.schema_version = HIGH_WATER_STORE_SCHEMA_VERSION;
        updated.repos.insert(key.into_owned(), sequence);
        self.save_locked(&mut guard, updated)?;
        Ok(sequence)
    }

    /// 显式重置单个仓库的高水位线（维护接口，绝不静默调用）。
    pub fn reset_repo(&self, repo: &str) -> UpdaterResult<bool> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let payload = self.load_locked(&mut guard)?;
        let key = normalize_repo_key_cow(repo);
        if !payload.repos.contains_key(key.as_ref()) {
            return Ok(false);
        }
        let mut updated = payload.clone();
        updated.repos.remove(key.as_ref());
        updated.schema_version = HIGH_WATER_STORE_SCHEMA_VERSION;
        self.save_locked(&mut guard, updated)?;
        Ok(true)
    }

    /// 显式清空全部仓库的高水位线（维护接口，绝不静默调用）。
    pub fn reset_all(&self) -> UpdaterResult<()> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let payload = HighWaterStorePayload {
            schema_version: HIGH_WATER_STORE_SCHEMA_VERSION,
            repos: BTreeMap::new(),
        };
        self.save_locked(&mut guard, payload)
    }

    fn load_locked<'a>(
        &self,
        cache: &'a mut HighWaterStoreCache,
    ) -> UpdaterResult<&'a HighWaterStorePayload> {
        validate_cache_path_syntax(&self.path)?;
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                cache.stamp = None;
                let payload = cache.payload.insert(HighWaterStorePayload {
                    schema_version: HIGH_WATER_STORE_SCHEMA_VERSION,
                    repos: BTreeMap::new(),
                });
                return Ok(payload);
            }
            Err(err) => return Err(UpdaterError::Io(err)),
        };

        if meta.file_type().is_symlink() {
            cache.stamp = None;
            cache.payload = None;
            return Err(UpdaterError::InvalidConfig(format!(
                "refusing to read symlink discovery high-water store `{}`",
                self.path.display()
            )));
        }
        if !meta.file_type().is_file() {
            cache.stamp = None;
            cache.payload = None;
            return Err(UpdaterError::InvalidConfig(format!(
                "discovery high-water store is not a regular file: `{}`",
                self.path.display()
            )));
        }

        let stamp = FileStamp::from_metadata(&meta);
        if cache.stamp != Some(stamp) || cache.payload.is_none() {
            let Some(raw) = read_bounded_regular_file_utf8(&self.path, MAX_HIGH_WATER_STORE_BYTES)?
            else {
                cache.stamp = None;
                let payload = cache.payload.insert(HighWaterStorePayload {
                    schema_version: HIGH_WATER_STORE_SCHEMA_VERSION,
                    repos: BTreeMap::new(),
                });
                return Ok(payload);
            };
            let payload: HighWaterStorePayload = serde_json::from_str(&raw).map_err(|err| {
                cache.stamp = None;
                cache.payload = None;
                UpdaterError::InvalidConfig(format!(
                    "corrupted discovery high-water store `{}`: {err}",
                    self.path.display()
                ))
            })?;
            if payload.schema_version != HIGH_WATER_STORE_SCHEMA_VERSION {
                cache.stamp = None;
                cache.payload = None;
                return Err(UpdaterError::InvalidConfig(format!(
                    "unsupported discovery high-water store schema_version {}, expected {HIGH_WATER_STORE_SCHEMA_VERSION}",
                    payload.schema_version
                )));
            }
            if payload.repos.len() > MAX_HIGH_WATER_STORE_REPOS {
                cache.stamp = None;
                cache.payload = None;
                return Err(UpdaterError::InvalidConfig(format!(
                    "discovery high-water store exceeds maximum repository count ({} > {MAX_HIGH_WATER_STORE_REPOS})",
                    payload.repos.len()
                )));
            }
            for key in payload.repos.keys() {
                if key.is_empty()
                    || key.len() > MAX_REPO_KEY_BYTES
                    || key.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
                {
                    cache.stamp = None;
                    cache.payload = None;
                    return Err(UpdaterError::InvalidConfig(format!(
                        "discovery high-water store contains invalid repository key `{key}`"
                    )));
                }
            }

            cache.stamp = Some(stamp);
            cache.payload = Some(payload);
        }

        // 仅凭 stat 指纹确认磁盘未变动时直接命中内存缓存，跳过热路径文件读取与 JSON 解析。
        cache.payload.as_ref().ok_or_else(|| {
            UpdaterError::InvalidConfig(String::from("discovery high-water cache state missing"))
        })
    }

    fn save_locked(
        &self,
        cache: &mut HighWaterStoreCache,
        payload: HighWaterStorePayload,
    ) -> UpdaterResult<()> {
        let json = serde_json::to_vec_pretty(&payload).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "failed to serialize discovery high-water store: {err}"
            ))
        })?;
        write_file_atomic_no_follow(&self.path, &json, MAX_HIGH_WATER_STORE_BYTES)?;
        cache.stamp = fs::symlink_metadata(&self.path)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && m.file_type().is_file())
            .map(|m| FileStamp::from_metadata(&m));
        cache.payload = Some(payload);
        Ok(())
    }
}

/// 多途径并发/回退发现参数。
#[derive(Clone)]
pub struct MultiSourceDiscoveryOptions {
    /// 目标仓库标识（`owner/repo`）。
    pub repo: String,
    /// 目标发布通道（`Stable` 或 `Preview`）。
    pub channel: ReleaseChannel,
    /// 目标平台标识（如 `linux-x64`、`windows-x64`）。
    pub target_platform: String,
    /// 当前已安装版本号（用于过滤不高于当前版本的候选）。
    pub current_version: Option<String>,
    /// 宿主配置的自定义静态通道索引 URL 列表（走镜像池 + 直连）。
    pub channel_index_urls: Vec<String>,
    /// 可选仓库默认静态通道索引 URL 覆写（便于本地回环集成测试）。
    pub default_channel_index_url_override: Option<String>,
    /// 可选 `Stable` 通道最新平台清单兜底 URL 覆写（便于本地回环集成测试）。
    pub latest_manifest_url_override: Option<String>,
    /// 可选 GitHub Releases REST API URL 覆写（便于本地回环集成测试）。
    pub api_url_override: Option<String>,
    /// 可选 Ed25519 验签器；配置后静态索引与 `latest` 平台清单兜底强制验签。
    pub signature_verifier: Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
    /// 可选本地持久化高水位线存储（按仓库标识隔离）。
    pub high_water_store: Option<Arc<DiscoveryHighWaterStore>>,
    /// 首条合法静态通道索引到达后的短聚合等待窗口。
    pub aggregation_window: Duration,
    /// 可选取消令牌。
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for MultiSourceDiscoveryOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MultiSourceDiscoveryOptions")
            .field("repo", &self.repo)
            .field("channel", &self.channel)
            .field("target_platform", &self.target_platform)
            .field("current_version", &self.current_version)
            .field("channel_index_urls", &self.channel_index_urls)
            .field("has_signature_verifier", &self.signature_verifier.is_some())
            .field("has_high_water_store", &self.high_water_store.is_some())
            .field("aggregation_window", &self.aggregation_window)
            .finish()
    }
}

impl MultiSourceDiscoveryOptions {
    /// 使用推荐默认聚合窗口构造多途径发现配置。
    #[must_use]
    pub fn new(
        repo: impl Into<String>,
        channel: ReleaseChannel,
        target_platform: impl Into<String>,
        current_version: Option<String>,
    ) -> Self {
        Self {
            repo: repo.into(),
            channel,
            target_platform: target_platform.into(),
            current_version,
            channel_index_urls: Vec::new(),
            default_channel_index_url_override: None,
            latest_manifest_url_override: None,
            api_url_override: None,
            signature_verifier: None,
            high_water_store: None,
            aggregation_window: Duration::from_millis(DEFAULT_DISCOVERY_AGGREGATION_WINDOW_MS),
            cancel_flag: None,
        }
    }
}

/// 按多途径仲裁策略执行版本发现（使用进程级共享 `ETag` 缓存）。
pub fn discover_release_multi_source(
    client: &MirrorHttpClient,
    options: &MultiSourceDiscoveryOptions,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    discover_release_multi_source_with_cache(client, options, shared_release_discovery_cache())
}

/// 按多途径仲裁策略执行版本发现（支持注入自定义 `ETag` 缓存，便于离线测试）。
///
/// 发现顺序与仲裁规则：
/// 1. 若配置了 `signature_verifier`，并发查询 `channel_index_urls` 与仓库默认固定静态索引资产；
///    首条合法索引返回后开启 `aggregation_window` 短聚合窗口，按最高 `sequence` / `SemVer` 胜出，
///    再经高水位线拒绝回放降级；
/// 2. 若静态索引未命中且通道为 `Stable` 且配置了 `signature_verifier`，经镜像池拉取
///    `releases/latest/download/update-manifest-{platform}.json` 并强制验签作为无 API 兜底；
/// 3. 最终回退到直连 GitHub Releases REST API（带 `ETag` 缓存，异常响应绝不入缓存）；
/// 4. 若全部途径均失败，按 `回放/签名 > SuspectedHijack > RateLimited > 404 > 网络/离线` 优先级返回结构化错误。
pub fn discover_release_multi_source_with_cache(
    client: &MirrorHttpClient,
    options: &MultiSourceDiscoveryOptions,
    api_cache: &ReleaseDiscoveryCache,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    let repo = options.repo.trim().trim_matches('/');
    if repo.is_empty() {
        return Err(UpdaterError::InvalidConfig(String::from(
            "discovery repo must not be empty",
        )));
    }
    let normalized_repo = normalize_repo_key_cow(repo);
    let mut errors: Vec<UpdaterError> = Vec::new();

    // 途径 1：并发查询签名的静态通道索引（自定义 URL + 仓库默认固定资产）
    if let Some(ref verifier) = options.signature_verifier {
        let index_urls = build_dedup_channel_index_urls(repo, options);
        if !index_urls.is_empty() {
            let (winners, idx_errors) = fetch_and_verify_channel_indices_concurrently(
                client,
                &index_urls,
                normalized_repo.as_ref(),
                Arc::clone(verifier),
                options.aggregation_window,
                options.cancel_flag.as_ref(),
            );
            errors.extend(idx_errors);

            if let Some(best) = select_winning_channel_index(winners, options.channel) {
                // 高水位线防冻结回放校验：一旦低于本地已见最高 sequence 立即 Fail-Closed 终止
                if let Some(ref store) = options.high_water_store {
                    store.record_or_reject_replay(repo, best.sequence)?;
                }
                return resolve_discovered_from_channel_index(
                    repo,
                    &best,
                    options.channel,
                    &options.target_platform,
                    options.current_version.as_deref(),
                );
            }
        }
    }

    // 途径 2 & 3：Stable 通道并发竞速「最新平台清单（镜像+原站）」与「GitHub Releases API（镜像+原站）」，
    // 任一途径返回合法结果即刻胜出并取消慢路径；Preview 通道直接走支持镜像池的 Releases API。
    let api_url: Cow<'_, str> = match options.api_url_override.as_deref() {
        Some(url) => Cow::Borrowed(url),
        None => Cow::Owned(github_releases_api_url(repo)),
    };

    if options.channel == ReleaseChannel::Stable {
        let latest_url: Cow<'_, str> = match options.latest_manifest_url_override.as_deref() {
            Some(url) => Cow::Borrowed(url),
            None => Cow::Owned(github_latest_platform_manifest_url(
                repo,
                &options.target_platform,
            )),
        };
        match race_stable_manifest_and_api(
            client,
            repo,
            &options.target_platform,
            options.current_version.as_deref(),
            latest_url.as_ref(),
            api_url.as_ref(),
            options.signature_verifier.clone(),
            api_cache,
            options.cancel_flag.as_ref(),
        ) {
            Ok(result) => return Ok(result),
            Err(race_errors) => {
                errors.extend(race_errors);
                return Err(select_highest_priority_discovery_error(errors));
            }
        }
    }

    match discover_github_release_from_api_url(
        client,
        api_url.as_ref(),
        repo,
        options.channel,
        &options.target_platform,
        options.current_version.as_deref(),
        api_cache,
        options.cancel_flag.clone(),
    ) {
        Ok(result) => Ok(result),
        Err(err) => {
            errors.push(err);
            Err(select_highest_priority_discovery_error(errors))
        }
    }
}

/// 通过 [`MirrorHttpClient`] 查询 GitHub Releases API（支持镜像池与原站并发竞速 + 进程级 `ETag` 缓存）
/// 并筛选资产就绪的最高版本。
///
/// 遵循全局镜像路由策略（`DirectOnly` 仅直连原站；`Auto` / `MirrorFirst` 允许镜像池与原站并发竞速，
/// 镜像跳自动剥离认证头并开启 JSON 劫持哨兵）；拿到目标 Tag 后返回的 `asset_base_url`
/// 可无缝复用下游镜像加速与断点续传链路。
pub fn discover_github_release(
    client: &MirrorHttpClient,
    repo: &str,
    channel: ReleaseChannel,
    target_platform: &str,
    current_version: Option<&str>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    let api_url = github_releases_api_url(repo);
    discover_github_release_from_api_url(
        client,
        &api_url,
        repo,
        channel,
        target_platform,
        current_version,
        shared_release_discovery_cache(),
        cancel_flag,
    )
}

/// 从指定 Releases API URL 执行发现（便于注入自定义缓存与本地回环测试服务）。
///
/// 404 精确语义：当 API 发现端点本身返回 HTTP 404 时显式返回 `Err`，不再静默吞并；
/// 仅当 API 响应解析成功且确认目标版本尚无当前平台清单资产（发版窗口期）或已最新时返回 `Ok(None)`。
#[expect(
    clippy::too_many_arguments,
    reason = "explicit API URL and cache injection seam for deterministic loopback testing"
)]
pub fn discover_github_release_from_api_url(
    client: &MirrorHttpClient,
    api_url: &str,
    repo: &str,
    channel: ReleaseChannel,
    target_platform: &str,
    current_version: Option<&str>,
    cache: &ReleaseDiscoveryCache,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    let cached = cache.get(api_url);
    let (result, cache_update) = fetch_github_releases_api_with_snapshot(
        client,
        api_url,
        repo,
        channel,
        target_platform,
        current_version,
        cached,
        cancel_flag,
    );
    if let Some((etag, releases)) = cache_update {
        cache.insert(api_url, &etag, releases);
    }
    result
}

/// 规范化仓库标识（去除首尾空白与 `/` 并转 ASCII 小写），已在规范形态时零分配借用返回。
fn normalize_repo_key_cow(repo: &str) -> Cow<'_, str> {
    let trimmed = repo.trim().trim_matches('/');
    if trimmed.bytes().all(|b| !b.is_ascii_uppercase()) {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(trimmed.to_ascii_lowercase())
    }
}

fn build_dedup_channel_index_urls(
    repo: &str,
    options: &MultiSourceDiscoveryOptions,
) -> Vec<String> {
    let mut urls = Vec::with_capacity(options.channel_index_urls.len().saturating_add(1));
    for raw in &options.channel_index_urls {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !urls.iter().any(|existing: &String| existing == trimmed) {
            urls.push(trimmed.to_string());
        }
    }
    let default_url: Cow<'_, str> = match options
        .default_channel_index_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(custom) => Cow::Borrowed(custom),
        None => Cow::Owned(github_default_channel_index_url(repo)),
    };
    if !urls
        .iter()
        .any(|existing| existing.as_str() == default_url.as_ref())
    {
        urls.push(default_url.into_owned());
    }
    urls
}

fn fetch_and_verify_channel_indices_concurrently(
    client: &MirrorHttpClient,
    urls: &[String],
    expected_repo_key: &str,
    verifier: Arc<dyn ManifestSignatureVerifier + Send + Sync>,
    aggregation_window: Duration,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> (Vec<ChannelIndex>, Vec<UpdaterError>) {
    let total = urls.len();
    let (tx, rx) = mpsc::channel::<UpdaterResult<ChannelIndex>>();
    let window_cancel = Arc::new(AtomicBool::new(false));
    let mut valid = Vec::with_capacity(total);
    let mut errors = Vec::new();
    let expected_repo_shared: Arc<str> = Arc::from(expected_repo_key);

    for url in urls {
        let tx_clone = tx.clone();
        let client_clone = client.clone();
        let url_owned = url.clone();
        let expected_repo = Arc::clone(&expected_repo_shared);
        let verifier_clone = Arc::clone(&verifier);
        let window_cancel_clone = Arc::clone(&window_cancel);
        let external_cancel_clone = cancel_flag.cloned();

        // 使用 detached 线程并发探测，避免 std::thread::scope 退出时隐式 join 阻塞等待慢源或挂起源。
        std::thread::spawn(move || {
            let res = (|| -> UpdaterResult<ChannelIndex> {
                if window_cancel_clone.load(Ordering::Relaxed)
                    || external_cancel_clone
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    return Err(UpdaterError::Cancelled);
                }
                let mut opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
                opts.cancel_flag = Some(Arc::clone(&window_cancel_clone));
                let resp = client_clone.get_bytes(&url_owned, &opts, None)?;
                ensure_bounded_discovery_body(&resp.bytes, "channel index")?;
                let text = String::from_utf8(resp.bytes).map_err(|err| {
                    UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
                        "channel index response is not valid UTF-8: {err}"
                    )))
                })?;
                let index = parse_and_verify_channel_index(&text, verifier_clone.as_ref())?;
                let actual_repo = normalize_repo_key_cow(&index.repo);
                if actual_repo.as_ref() != expected_repo.as_ref() {
                    return Err(UpdaterError::CoreUpdate(UpdateError::Signature(format!(
                        "channel index repo mismatch: expected `{expected_repo}`, got `{actual_repo}`"
                    ))));
                }
                Ok(index)
            })();
            let _ = tx_clone.send(res);
        });
    }
    drop(tx);

    let poll_interval = Duration::from_millis(50);
    let mut received = 0usize;
    let mut deadline: Option<Instant> = None;
    while received < total {
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        let recv_result = match deadline {
            None => {
                if cancel_flag.is_some() {
                    rx.recv_timeout(poll_interval)
                } else {
                    rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                }
            }
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    break;
                }
                let remaining = dl.saturating_duration_since(now);
                let wait = if cancel_flag.is_some() {
                    remaining.min(poll_interval)
                } else {
                    remaining
                };
                rx.recv_timeout(wait)
            }
        };
        match recv_result {
            Ok(Ok(idx)) => {
                received += 1;
                if deadline.is_none() {
                    deadline = Some(Instant::now() + aggregation_window);
                }
                valid.push(idx);
            }
            Ok(Err(err)) => {
                received += 1;
                errors.push(err);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
        }
    }

    // 窗口到期、全部返回或外部取消后立即通知仍在途的慢源终止，绝不阻塞主流程。
    window_cancel.store(true, Ordering::Release);
    (valid, errors)
}

fn select_winning_channel_index(
    indices: Vec<ChannelIndex>,
    channel: ReleaseChannel,
) -> Option<ChannelIndex> {
    indices.into_iter().max_by(|a, b| {
        a.sequence.cmp(&b.sequence).then_with(|| {
            let va = channel_entry_semver(a.channel(channel));
            let vb = channel_entry_semver(b.channel(channel));
            va.cmp(&vb)
        })
    })
}

fn channel_entry_semver(entry: Option<&ChannelEntry>) -> Option<SemVer> {
    entry.and_then(|e| e.semver().ok())
}

fn resolve_discovered_from_channel_index(
    repo: &str,
    index: &ChannelIndex,
    channel: ReleaseChannel,
    target_platform: &str,
    current_version: Option<&str>,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    let Some(entry) = index.channel(channel) else {
        return Ok(None);
    };
    let target_semver = entry.semver()?;
    if let Some(current_raw) = current_version {
        let current_semver = SemVer::parse(current_raw)?;
        let policy = VersionPolicy {
            channel,
            allow_downgrade: false,
            allow_reinstall: false,
        };
        if !policy.should_update(&current_semver, &target_semver) {
            return Ok(None);
        }
    }

    // 404 精确语义：已通过签名索引确认目标版本存在，但当前平台清单尚未就绪（发版窗口期）-> 静默返回 UpToDate
    let Some(asset) = entry.find_platform_asset(target_platform) else {
        return Ok(None);
    };

    let manifest_asset_name = platform_manifest_asset_name(target_platform);
    let asset_base_url = asset
        .asset_base_url
        .clone()
        .unwrap_or_else(|| github_release_download_base_url(repo, &entry.tag));
    let release_url = entry
        .release_url
        .clone()
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/tag/{}", entry.tag));

    Ok(Some(DiscoveredRelease {
        tag: entry.tag.clone(),
        version: target_semver,
        prerelease: entry.prerelease,
        asset_base_url,
        release_url,
        manifest_asset_name,
        manifest_url: asset.manifest_url.clone(),
        from_etag_cache: false,
        source: DiscoverySource::ChannelIndex,
        index_sequence: Some(index.sequence),
        manifest_sha256: asset.manifest_sha256.clone(),
        release_notes: None,
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal concurrent race coordinator between latest platform manifest and GitHub releases API"
)]
fn race_stable_manifest_and_api(
    client: &MirrorHttpClient,
    repo: &str,
    target_platform: &str,
    current_version: Option<&str>,
    latest_manifest_url: &str,
    api_url: &str,
    verifier: Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
    api_cache: &ReleaseDiscoveryCache,
    external_cancel: Option<&Arc<AtomicBool>>,
) -> Result<Option<DiscoveredRelease>, Vec<UpdaterError>> {
    enum RaceOutcome {
        Manifest(UpdaterResult<Option<DiscoveredRelease>>),
        Api {
            result: UpdaterResult<Option<DiscoveredRelease>>,
            cache_update: Option<ApiEtagSnapshot>,
        },
    }

    let race_cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<RaceOutcome>();
    let repo_shared: Arc<str> = Arc::from(repo);
    let plat_shared: Arc<str> = Arc::from(target_platform);
    let ver_shared: Option<Arc<str>> = current_version.map(Arc::from);

    // 途径 2：Stable 最新平台清单（经镜像池 + 原站并发竞速）
    {
        let tx_m = tx.clone();
        let client_m = client.clone();
        let url_m = latest_manifest_url.to_string();
        let repo_m = Arc::clone(&repo_shared);
        let plat_m = Arc::clone(&plat_shared);
        let ver_m = ver_shared.clone();
        let cancel_m = Arc::clone(&race_cancel);
        std::thread::spawn(move || {
            let res = fetch_and_verify_latest_platform_manifest(
                &client_m,
                &url_m,
                &repo_m,
                &plat_m,
                ver_m.as_deref(),
                verifier
                    .as_deref()
                    .map(|v| v as &dyn ManifestSignatureVerifier),
                Some(cancel_m),
            );
            let _ = tx_m.send(RaceOutcome::Manifest(res));
        });
    }

    // 途径 3：GitHub Releases REST API（经镜像池 + 原站并发竞速 + ETag 缓存）
    {
        let tx_a = tx.clone();
        let client_a = client.clone();
        let api_url_a = api_url.to_string();
        let repo_a = Arc::clone(&repo_shared);
        let plat_a = Arc::clone(&plat_shared);
        let ver_a = ver_shared;
        let cached_a = api_cache.get(api_url);
        let cancel_a = Arc::clone(&race_cancel);
        std::thread::spawn(move || {
            let (result, cache_update) = fetch_github_releases_api_with_snapshot(
                &client_a,
                &api_url_a,
                &repo_a,
                ReleaseChannel::Stable,
                &plat_a,
                ver_a.as_deref(),
                cached_a,
                Some(cancel_a),
            );
            let _ = tx_a.send(RaceOutcome::Api {
                result,
                cache_update,
            });
        });
    }
    drop(tx);

    let poll_interval = Duration::from_millis(50);
    let mut errors = Vec::with_capacity(2);
    let mut received = 0usize;
    while received < 2 {
        if external_cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            race_cancel.store(true, Ordering::Release);
            errors.push(UpdaterError::Cancelled);
            return Err(errors);
        }
        let recv_res = if external_cancel.is_some() {
            rx.recv_timeout(poll_interval)
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        match recv_res {
            Ok(RaceOutcome::Manifest(Ok(found))) => {
                race_cancel.store(true, Ordering::Release);
                return Ok(found);
            }
            Ok(RaceOutcome::Manifest(Err(err))) => {
                received += 1;
                errors.push(err);
            }
            Ok(RaceOutcome::Api {
                result: Ok(found),
                cache_update,
            }) => {
                race_cancel.store(true, Ordering::Release);
                if let Some((etag, releases)) = cache_update {
                    api_cache.insert(api_url, &etag, releases);
                }
                return Ok(found);
            }
            Ok(RaceOutcome::Api {
                result: Err(err), ..
            }) => {
                received += 1;
                errors.push(err);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    race_cancel.store(true, Ordering::Release);
    Err(errors)
}

type ApiEtagSnapshot = (String, Arc<[ReleaseMetadata]>);

#[expect(
    clippy::too_many_arguments,
    reason = "detached thread helper carrying owned ETag snapshot for concurrent discovery race"
)]
fn fetch_github_releases_api_with_snapshot(
    client: &MirrorHttpClient,
    api_url: &str,
    repo: &str,
    channel: ReleaseChannel,
    target_platform: &str,
    current_version: Option<&str>,
    cached: Option<CachedReleasesEntry>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> (
    UpdaterResult<Option<DiscoveredRelease>>,
    Option<ApiEtagSnapshot>,
) {
    let mut opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
    opts.cancel_flag = cancel_flag;
    opts.headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    opts.headers.insert(
        HeaderName::from_static("x-github-api-version"),
        HeaderValue::from_static("2022-11-28"),
    );
    if let Some(ref entry) = cached
        && let Ok(val) = HeaderValue::from_str(&entry.etag)
    {
        opts.headers.insert(IF_NONE_MATCH, val);
    }

    let resp = match client.get_bytes(api_url, &opts, None) {
        Ok(resp) => resp,
        Err(err) => return (Err(err), None),
    };

    let (releases, from_etag_cache, cache_update) = if resp.status_code == 304 {
        let Some(entry) = cached else {
            return (Ok(None), None);
        };
        (entry.releases, true, None)
    } else {
        if let Err(err) = ensure_bounded_discovery_body(&resp.bytes, "GitHub releases API") {
            return (Err(err), None);
        }
        let text = match String::from_utf8(resp.bytes) {
            Ok(text) => text,
            Err(err) => {
                return (
                    Err(UpdaterError::CoreUpdate(UpdateError::InvalidManifest(
                        format!("GitHub releases API response is not valid UTF-8: {err}"),
                    ))),
                    None,
                );
            }
        };
        // 仅在 JSON 严格解析成功后才允许写入 ETag 缓存，严禁缓存异常/HTML/空响应
        let parsed = match parse_github_releases_json(repo, &text) {
            Ok(parsed) => parsed,
            Err(err) => return (Err(UpdaterError::CoreUpdate(err)), None),
        };
        let shared: Arc<[ReleaseMetadata]> = Arc::from(parsed);
        let update = resp.etag.and_then(|etag| {
            sanitize_etag_value(&etag).map(|clean| (clean.to_string(), Arc::clone(&shared)))
        });
        (shared, false, update)
    };

    let mut discovered = match select_ready_release_for_platform(
        repo,
        &releases,
        channel,
        target_platform,
        current_version,
    ) {
        Ok(d) => d,
        Err(err) => return (Err(err), cache_update),
    };
    if let Some(ref mut item) = discovered {
        item.from_etag_cache = from_etag_cache;
    }
    (Ok(discovered), cache_update)
}

fn fetch_and_verify_latest_platform_manifest(
    client: &MirrorHttpClient,
    latest_manifest_url: &str,
    repo: &str,
    target_platform: &str,
    current_version: Option<&str>,
    verifier: Option<&dyn ManifestSignatureVerifier>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> UpdaterResult<Option<DiscoveredRelease>> {
    let mut opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
    opts.cancel_flag = cancel_flag;
    let resp = client.get_bytes(latest_manifest_url, &opts, None)?;
    ensure_bounded_discovery_body(&resp.bytes, "latest platform manifest")?;
    let text = String::from_utf8(resp.bytes).map_err(|err| {
        UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
            "latest platform manifest is not valid UTF-8: {err}"
        )))
    })?;
    let manifest = UpdateManifest::from_json(&text)?;
    manifest.validate()?;
    if let Some(verifier) = verifier {
        manifest.verify_signature(verifier)?;
    }

    let target_semver = SemVer::parse(&manifest.version)?;
    if target_semver.is_prerelease() || manifest.channel.eq_ignore_ascii_case("preview") {
        return Err(UpdaterError::CoreUpdate(UpdateError::InvalidManifest(
            format!(
                "stable latest manifest fallback rejected prerelease version `{}`",
                manifest.version
            ),
        )));
    }
    if let Some(current_raw) = current_version {
        let current_semver = SemVer::parse(current_raw)?;
        let policy = VersionPolicy {
            channel: ReleaseChannel::Stable,
            allow_downgrade: false,
            allow_reinstall: false,
        };
        if !policy.should_update(&current_semver, &target_semver) {
            return Ok(None);
        }
    }

    let tag = format!("v{}", manifest.version);
    let asset_base_url = github_release_download_base_url(repo, &tag);
    let manifest_asset_name = platform_manifest_asset_name(target_platform);
    let release_url = format!("https://github.com/{repo}/releases/tag/{tag}");

    Ok(Some(DiscoveredRelease {
        tag,
        version: target_semver,
        prerelease: false,
        asset_base_url,
        release_url,
        manifest_asset_name,
        manifest_url: latest_manifest_url.to_string(),
        from_etag_cache: false,
        source: DiscoverySource::LatestPlatformManifest,
        index_sequence: None,
        manifest_sha256: None,
        release_notes: manifest.release_notes.clone(),
    }))
}

fn select_highest_priority_discovery_error(mut errors: Vec<UpdaterError>) -> UpdaterError {
    if errors.is_empty() {
        return UpdaterError::network("all release discovery sources failed", None);
    }
    let best_idx = errors
        .iter()
        .enumerate()
        .max_by_key(|(_, err)| discovery_error_priority(err))
        .map_or(0, |(idx, _)| idx);
    errors.swap_remove(best_idx)
}

const fn discovery_error_priority(err: &UpdaterError) -> u8 {
    match err {
        UpdaterError::CoreUpdate(UpdateError::Signature(_)) => 60,
        UpdaterError::SuspectedHijack { .. } => 50,
        UpdaterError::RateLimited { .. } => 40,
        UpdaterError::Network {
            status_code: Some(429),
            ..
        } => 40,
        UpdaterError::Network {
            status_code: Some(404),
            ..
        } => 30,
        UpdaterError::Network {
            is_network_related: true,
            ..
        } => 20,
        _ => 10,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::thread;

    use super::*;
    use crate::network::mirror::{
        MirrorHealthTier, MirrorRoutingMode, MirrorRuleMode, UrlMirrorRule,
    };
    use crate::network::profile::SharedNetworkProfile;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_test_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "unbound-updater-discovery-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_releases_json() -> &'static str {
        r#"[
            {
                "tag_name": "v2.1.0-draft",
                "draft": true,
                "prerelease": false,
                "assets": [
                    {
                        "name": "update-manifest-windows-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.1.0-draft/update-manifest-windows-x64.json",
                        "size": 100
                    },
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.1.0-draft/update-manifest-linux-x64.json",
                        "size": 100
                    }
                ]
            },
            {
                "tag_name": "v2.0.0-rc.1",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "update-manifest-windows-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.0.0-rc.1/update-manifest-windows-x64.json",
                        "size": 512
                    }
                ]
            },
            {
                "tag_name": "v1.5.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "update-manifest-windows-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v1.5.0/update-manifest-windows-x64.json",
                        "size": 500
                    },
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v1.5.0/update-manifest-linux-x64.json",
                        "size": 500
                    }
                ]
            }
        ]"#
    }

    #[test]
    fn preview_channel_skips_draft_and_handles_partial_platform_assets() {
        let releases = parse_github_releases_json("unbound-ui/demo", sample_releases_json())
            .expect("parse sample releases");

        // Windows 资产已在 Preview v2.0.0-rc.1 就绪 -> 正常发现更新
        let win = select_ready_release_for_platform(
            "unbound-ui/demo",
            &releases,
            ReleaseChannel::Preview,
            "windows-x64",
            Some("1.5.0"),
        )
        .expect("select windows")
        .expect("windows update available");
        assert_eq!(win.tag, "v2.0.0-rc.1");
        assert!(win.prerelease);
        assert_eq!(
            win.asset_base_url,
            "https://github.com/unbound-ui/demo/releases/download/v2.0.0-rc.1"
        );

        // Linux 尚未上传 v2.0.0-rc.1 资产且当前已是 1.5.0 -> 静默返回 None（UpToDate），绝不报错
        let linux_up_to_date = select_ready_release_for_platform(
            "unbound-ui/demo",
            &releases,
            ReleaseChannel::Preview,
            "linux-x64",
            Some("1.5.0"),
        )
        .expect("select linux");
        assert!(linux_up_to_date.is_none());

        // 若 Linux 当前在 1.4.0，跳过未就绪的 v2.0.0-rc.1 并自动回退到已就绪的 v1.5.0
        let linux_fallback = select_ready_release_for_platform(
            "unbound-ui/demo",
            &releases,
            ReleaseChannel::Preview,
            "linux-x64",
            Some("1.4.0"),
        )
        .expect("select linux fallback")
        .expect("fallback to v1.5.0");
        assert_eq!(linux_fallback.tag, "v1.5.0");
        assert!(!linux_fallback.prerelease);
    }

    #[test]
    fn stable_ignores_preview_while_preview_picks_highest_across_both() {
        let json = r#"[
            {
                "tag_name": "v2.0.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.0.0/update-manifest-linux-x64.json",
                        "size": 400
                    }
                ]
            },
            {
                "tag_name": "v2.0.0-rc.2",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.0.0-rc.2/update-manifest-linux-x64.json",
                        "size": 400
                    }
                ]
            },
            {
                "tag_name": "v2.1.0-beta.1",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.1.0-beta.1/update-manifest-linux-x64.json",
                        "size": 420
                    }
                ]
            }
        ]"#;
        let releases =
            parse_github_releases_json("unbound-ui/demo", json).expect("parse channel releases");

        // Stable 忽略 v2.1.0-beta.1，选中 v2.0.0
        let stable = select_ready_release_for_platform(
            "unbound-ui/demo",
            &releases,
            ReleaseChannel::Stable,
            "linux-x64",
            Some("1.0.0"),
        )
        .expect("stable select")
        .expect("stable update");
        assert_eq!(stable.tag, "v2.0.0");
        assert!(!stable.prerelease);

        // Preview 同时比较 Stable（v2.0.0）与 Preview（v2.1.0-beta.1），取最高 SemVer
        let preview = select_ready_release_for_platform(
            "unbound-ui/demo",
            &releases,
            ReleaseChannel::Preview,
            "linux-x64",
            Some("2.0.0"),
        )
        .expect("preview select")
        .expect("preview update");
        assert_eq!(preview.tag, "v2.1.0-beta.1");
        assert!(preview.prerelease);

        // 若 v2.1.0-beta.1 尚无该平台资产，Preview 也能从 v2.0.0-rc.2 升到更高的正式版 v2.0.0
        let releases_without_beta_asset = vec![
            releases[0].clone(),
            releases[1].clone(),
            ReleaseMetadata::github("unbound-ui/demo", "v2.1.0-beta.1", true).expect("beta"),
        ];
        let preview_to_stable = select_ready_release_for_platform(
            "unbound-ui/demo",
            &releases_without_beta_asset,
            ReleaseChannel::Preview,
            "linux-x64",
            Some("2.0.0-rc.2"),
        )
        .expect("preview to stable")
        .expect("upgrade to v2.0.0");
        assert_eq!(preview_to_stable.tag, "v2.0.0");
        assert!(!preview_to_stable.prerelease);
    }

    #[test]
    fn etag_cache_reuses_releases_on_http_304_without_mirror_rewrite() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let body = sample_releases_json().to_string();

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).expect("read req");
                let req_text = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                let count = hits_bg.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1-etag\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).expect("write 200");
                } else {
                    assert!(
                        req_text.contains("if-none-match: \"v1-etag\""),
                        "expected If-None-Match header on second request, got:\n{req_text}"
                    );
                    let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"v1-etag\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).expect("write 304");
                }
            }
        });

        let profile = SharedNetworkProfile {
            mirror_routing_mode: MirrorRoutingMode::MirrorFirst,
            mirror_rules: UrlMirrorRule::builtin_github_mirrors(),
            ..SharedNetworkProfile::default()
        };
        let client = MirrorHttpClient::new(profile, "unbound-updater-test").expect("build client");
        let cache = ReleaseDiscoveryCache::new();
        let api_url = format!("http://{addr}/repos/unbound-ui/demo/releases?per_page=20");

        let first = discover_github_release_from_api_url(
            &client,
            &api_url,
            "unbound-ui/demo",
            ReleaseChannel::Preview,
            "windows-x64",
            Some("1.5.0"),
            &cache,
            None,
        )
        .expect("first discovery")
        .expect("first release");
        assert_eq!(first.tag, "v2.0.0-rc.1");
        assert!(!first.from_etag_cache);
        assert_eq!(cache.len(), 1);

        let second = discover_github_release_from_api_url(
            &client,
            &api_url,
            "unbound-ui/demo",
            ReleaseChannel::Preview,
            "windows-x64",
            Some("1.5.0"),
            &cache,
            None,
        )
        .expect("second discovery")
        .expect("cached release");
        assert_eq!(second.tag, "v2.0.0-rc.1");
        assert!(second.from_etag_cache);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        server.join().expect("server thread");
    }

    #[test]
    fn http_404_is_not_network_related_and_does_not_penalize_mirror_health() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            // 镜像与原站两次请求均返回 404
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf);
                let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found";
                stream.write_all(resp.as_bytes()).expect("write 404");
            }
        });

        let profile = SharedNetworkProfile {
            mirror_routing_mode: MirrorRoutingMode::MirrorFirst,
            mirror_rules: vec![UrlMirrorRule {
                id: String::from("test-mirror-404"),
                name: String::from("Test Mirror 404"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from("127.0.0.1")],
                target: format!("http://{addr}/mirror"),
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            }],
            ..SharedNetworkProfile::default()
        };
        let client = MirrorHttpClient::new(profile, "unbound-updater-test").expect("build client");

        let url = format!("http://{addr}/releases/download/v2.0.0/update-manifest-linux-x64.json");
        let err = client
            .get_bytes(&url, &MirrorRequestOptions::public_read_only(), None)
            .expect_err("404 should return error");
        assert!(err.is_not_found());
        assert!(!err.is_network_related());
        assert_eq!(err.http_status_code(), Some(404));

        // 关键断言：HTTP 404 绝不污染镜像健康度（连续失败计数仍为 0）
        let health_arc = client.health_tracker();
        let health = health_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            health.health_tier("test-mirror-404"),
            MirrorHealthTier::Healthy,
            "HTTP 404 must not penalize mirror health"
        );
        assert_eq!(
            health.effective_consecutive_failures_at("test-mirror-404", std::time::Instant::now()),
            0
        );

        server.join().expect("server thread");
    }

    #[test]
    fn etag_cache_persists_atomically_enforces_bounds_and_falls_back_on_malformed_file() {
        let root = unique_test_dir("etag-persist");
        let cache_path = root.join(DISCOVERY_ETAG_CACHE_FILE_NAME);
        let releases = Arc::<[ReleaseMetadata]>::from(
            parse_github_releases_json("unbound-ui/demo", sample_releases_json())
                .expect("parse releases"),
        );

        // 1. 写入与原子持久化 + 重复相同内容跳过写盘
        let cache = ReleaseDiscoveryCache::with_backing_path(cache_path.clone());
        let api_url = "https://api.github.com/repos/unbound-ui/demo/releases?per_page=20";
        cache.insert(api_url, "\"etag-1\"", Arc::clone(&releases));
        assert_eq!(cache.len(), 1);
        assert!(cache_path.is_file());

        // 非法 ETag（含 CRLF 或超长）绝不写入缓存
        cache.insert(
            "https://api.github.com/repos/unbound-ui/bad/releases",
            "\"bad\r\nheader\"",
            Arc::clone(&releases),
        );
        let huge_etag = "a".repeat(MAX_ETAG_VALUE_BYTES + 1);
        cache.insert(
            "https://api.github.com/repos/unbound-ui/huge/releases",
            &huge_etag,
            Arc::clone(&releases),
        );
        assert_eq!(cache.len(), 1);

        // 重新从磁盘加载应恢复有效缓存条目
        let reloaded = ReleaseDiscoveryCache::load_from_path(&cache_path);
        assert_eq!(reloaded.len(), 1);
        let entry = reloaded.get(api_url).expect("reloaded entry");
        assert_eq!(entry.etag.as_ref(), "\"etag-1\"");
        assert_eq!(entry.releases.len(), releases.len());

        // 2. 畸形 JSON 缓存安全回退为空缓存，绝不崩溃或阻断发现
        fs::write(&cache_path, b"{not-valid-json").unwrap();
        let fallback_corrupt = ReleaseDiscoveryCache::load_from_path(&cache_path);
        assert!(fallback_corrupt.is_empty());

        // 3. 超大缓存文件安全回退为空缓存
        fs::write(&cache_path, vec![b' '; MAX_ETAG_CACHE_FILE_BYTES + 1]).unwrap();
        let fallback_oversized = ReleaseDiscoveryCache::load_from_path(&cache_path);
        assert!(fallback_oversized.is_empty());

        // 4. 条目数硬上限驱逐最旧条目
        let bounded = ReleaseDiscoveryCache::new();
        for idx in 0..(MAX_ETAG_CACHE_ENTRIES + 5) {
            let url = format!("https://api.github.com/repos/unbound-ui/r{idx}/releases");
            let tag = format!("\"etag-{idx}\"");
            bounded.insert(&url, &tag, Arc::clone(&releases));
        }
        assert_eq!(bounded.len(), MAX_ETAG_CACHE_ENTRIES);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn high_water_store_enforces_size_bounds_and_avoids_redundant_writes() {
        let root = unique_test_dir("hwm-bounds");
        let store = DiscoveryHighWaterStore::in_updates_dir(&root);

        assert_eq!(store.get("unbound-ui/demo").unwrap(), None);
        assert_eq!(
            store
                .record_or_reject_replay("unbound-ui/demo", 10)
                .unwrap(),
            10
        );
        assert_eq!(store.get("UNBOUND-UI/DEMO").unwrap(), Some(10));

        // 相同 sequence 重复写入走零写盘幂等路径
        let meta_before = fs::symlink_metadata(store.path()).unwrap();
        assert_eq!(
            store
                .record_or_reject_replay("unbound-ui/demo", 10)
                .unwrap(),
            10
        );
        let meta_after = fs::symlink_metadata(store.path()).unwrap();
        assert_eq!(meta_before.len(), meta_after.len());
        assert_eq!(meta_before.modified().ok(), meta_after.modified().ok());

        // 低 sequence 严格拒绝回放
        assert!(matches!(
            store.record_or_reject_replay("unbound-ui/demo", 9),
            Err(UpdaterError::CoreUpdate(UpdateError::Signature(_)))
        ));

        // 磁盘文件超过体积硬上限时严格 Fail-Closed
        fs::write(store.path(), vec![b' '; MAX_HIGH_WATER_STORE_BYTES + 1]).unwrap();
        assert!(matches!(
            store.get("unbound-ui/demo"),
            Err(UpdaterError::InvalidConfig(_))
        ));

        // 显式 reset_all 可原子覆盖恢复干净状态
        store.reset_all().unwrap();
        assert_eq!(store.get("unbound-ui/demo").unwrap(), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_stores_refuse_symlinks_on_read_and_write() {
        use std::os::unix::fs::symlink;

        let root = unique_test_dir("symlink-discovery");
        let victim = root.join("victim.json");
        fs::write(&victim, b"untouched").unwrap();

        let hwm_link = root.join(DISCOVERY_HIGH_WATER_MARK_FILE_NAME);
        symlink(&victim, &hwm_link).unwrap();
        let store = DiscoveryHighWaterStore::new(hwm_link);
        assert!(matches!(
            store.get("unbound-ui/demo"),
            Err(UpdaterError::InvalidConfig(_))
        ));
        assert!(matches!(
            store.reset_all(),
            Err(UpdaterError::InvalidConfig(_))
        ));
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");

        let etag_link = root.join(DISCOVERY_ETAG_CACHE_FILE_NAME);
        symlink(&victim, &etag_link).unwrap();
        let cache = ReleaseDiscoveryCache::load_from_path(&etag_link);
        assert!(cache.is_empty());
        assert!(matches!(
            cache.persist_to_path(&etag_link),
            Err(UpdaterError::InvalidConfig(_))
        ));
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");

        let _ = fs::remove_dir_all(&root);
    }
}
