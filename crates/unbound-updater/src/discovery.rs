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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT, HeaderName, HeaderValue, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};
use unbound_updater_core::{
    CHANNEL_INDEX_FILENAME, ChannelEntry, ChannelIndex, ManifestSignatureVerifier, ReleaseChannel,
    ReleaseMetadata, SemVer, UpdateError, UpdateManifest, VersionPolicy,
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

/// 高水位线存储 Schema 版本号。
const HIGH_WATER_STORE_SCHEMA_VERSION: u32 = 1;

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
}

#[derive(Debug, Clone)]
struct CachedReleasesEntry {
    etag: String,
    releases: Vec<ReleaseMetadata>,
}

/// 进程内 GitHub Releases API `ETag` 缓存，配合 `If-None-Match` 降低未认证限流风险。
#[derive(Debug, Default)]
pub struct ReleaseDiscoveryCache {
    entries: Mutex<HashMap<String, CachedReleasesEntry>>,
}

impl ReleaseDiscoveryCache {
    /// 创建空的发现缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取指定 API URL 已缓存的 `ETag` 与发布列表快照。
    fn get(&self, api_url: &str) -> Option<CachedReleasesEntry> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(api_url).cloned()
    }

    /// 写入或刷新指定 API URL 的 `ETag` 与发布列表缓存。
    fn insert(&self, api_url: String, etag: String, releases: Vec<ReleaseMetadata>) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(api_url, CachedReleasesEntry { etag, releases });
    }

    /// 清空全部缓存条目。
    pub fn clear(&self) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
    }

    /// 返回当前已缓存的 API URL 数量。
    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.len()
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
    }))
}

/// 持久化在本地的发现高水位线存储（按规范化仓库标识严格隔离）。
///
/// 用于在多源静态通道索引竞速中拒绝陈旧但签名合法的回放响应（freeze attack）；
/// 文件损坏时严格 Fail-Closed，如需主动重置须显式调用 [`Self::reset_repo`] 或 [`Self::reset_all`]。
#[derive(Debug)]
pub struct DiscoveryHighWaterStore {
    path: PathBuf,
    io_lock: Mutex<()>,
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
            io_lock: Mutex::new(()),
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
        let _guard = self
            .io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let payload = self.load_locked()?;
        let key = normalize_repo_key(repo);
        Ok(payload.repos.get(&key).copied())
    }

    /// 校验并推进指定仓库的 `sequence` 高水位线；若 `sequence` 低于已见高水位线则拒绝回放。
    pub fn record_or_reject_replay(&self, repo: &str, sequence: u64) -> UpdaterResult<u64> {
        let _guard = self
            .io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut payload = self.load_locked()?;
        let key = normalize_repo_key(repo);
        if let Some(&seen) = payload.repos.get(&key) {
            if sequence < seen {
                return Err(UpdaterError::CoreUpdate(UpdateError::Signature(format!(
                    "channel index replay rollback rejected for `{key}`: high-water sequence is {seen}, received {sequence}"
                ))));
            }
            if sequence == seen {
                return Ok(seen);
            }
        }
        payload.schema_version = HIGH_WATER_STORE_SCHEMA_VERSION;
        payload.repos.insert(key, sequence);
        self.save_locked(&payload)?;
        Ok(sequence)
    }

    /// 显式重置单个仓库的高水位线（维护接口，绝不静默调用）。
    pub fn reset_repo(&self, repo: &str) -> UpdaterResult<bool> {
        let _guard = self
            .io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut payload = self.load_locked()?;
        let key = normalize_repo_key(repo);
        let removed = payload.repos.remove(&key).is_some();
        if removed {
            payload.schema_version = HIGH_WATER_STORE_SCHEMA_VERSION;
            self.save_locked(&payload)?;
        }
        Ok(removed)
    }

    /// 显式清空全部仓库的高水位线（维护接口，绝不静默调用）。
    pub fn reset_all(&self) -> UpdaterResult<()> {
        let _guard = self
            .io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let payload = HighWaterStorePayload {
            schema_version: HIGH_WATER_STORE_SCHEMA_VERSION,
            repos: BTreeMap::new(),
        };
        self.save_locked(&payload)
    }

    fn load_locked(&self) -> UpdaterResult<HighWaterStorePayload> {
        if !self.path.exists() {
            return Ok(HighWaterStorePayload {
                schema_version: HIGH_WATER_STORE_SCHEMA_VERSION,
                repos: BTreeMap::new(),
            });
        }
        let raw = fs::read_to_string(&self.path)?;
        let payload: HighWaterStorePayload = serde_json::from_str(&raw).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "corrupted discovery high-water store `{}`: {err}",
                self.path.display()
            ))
        })?;
        if payload.schema_version != HIGH_WATER_STORE_SCHEMA_VERSION {
            return Err(UpdaterError::InvalidConfig(format!(
                "unsupported discovery high-water store schema_version {}, expected {HIGH_WATER_STORE_SCHEMA_VERSION}",
                payload.schema_version
            )));
        }
        Ok(payload)
    }

    fn save_locked(&self, payload: &HighWaterStorePayload) -> UpdaterResult<()> {
        let json = serde_json::to_vec_pretty(payload).map_err(|err| {
            UpdaterError::InvalidConfig(format!(
                "failed to serialize discovery high-water store: {err}"
            ))
        })?;
        write_file_atomic_private(&self.path, &json)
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
    let normalized_repo = normalize_repo_key(repo);
    let mut errors: Vec<UpdaterError> = Vec::new();

    // 途径 1：并发查询签名的静态通道索引（自定义 URL + 仓库默认固定资产）
    if let Some(ref verifier) = options.signature_verifier {
        let index_urls = build_dedup_channel_index_urls(repo, options);
        if !index_urls.is_empty() {
            let (winners, idx_errors) = fetch_and_verify_channel_indices_concurrently(
                client,
                &index_urls,
                &normalized_repo,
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
    let api_url = options
        .api_url_override
        .clone()
        .unwrap_or_else(|| github_releases_api_url(repo));

    if options.channel == ReleaseChannel::Stable {
        let latest_url = options
            .latest_manifest_url_override
            .clone()
            .unwrap_or_else(|| github_latest_platform_manifest_url(repo, &options.target_platform));
        match race_stable_manifest_and_api(
            client,
            repo,
            &options.target_platform,
            options.current_version.as_deref(),
            &latest_url,
            &api_url,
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
        &api_url,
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
    // 启用镜像池并发竞速、短超时与 JSON 内容哨兵（DirectOnly 模式由传输层自动尊重并仅直连原站）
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

    let cached = cache.get(api_url);
    if let Some(ref entry) = cached
        && let Ok(val) = HeaderValue::from_str(&entry.etag)
    {
        opts.headers.insert(IF_NONE_MATCH, val);
    }

    let resp = client.get_bytes(api_url, &opts, None)?;

    let (releases, from_etag_cache) = if resp.status_code == 304 {
        let Some(entry) = cached else {
            return Ok(None);
        };
        (entry.releases, true)
    } else {
        let text = String::from_utf8(resp.bytes).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
                "GitHub releases API response is not valid UTF-8: {err}"
            )))
        })?;
        // 仅在 JSON 严格解析成功后才允许写入 ETag 缓存，严禁缓存异常/HTML/空响应
        let parsed = parse_github_releases_json(repo, &text).map_err(UpdaterError::CoreUpdate)?;
        if let Some(etag) = resp.etag {
            cache.insert(api_url.to_string(), etag, parsed.clone());
        }
        (parsed, false)
    };

    let mut discovered = select_ready_release_for_platform(
        repo,
        &releases,
        channel,
        target_platform,
        current_version,
    )?;
    if let Some(ref mut item) = discovered {
        item.from_etag_cache = from_etag_cache;
    }
    Ok(discovered)
}

fn normalize_repo_key(repo: &str) -> String {
    repo.trim().trim_matches('/').to_ascii_lowercase()
}

fn build_dedup_channel_index_urls(
    repo: &str,
    options: &MultiSourceDiscoveryOptions,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for raw in &options.channel_index_urls {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            urls.push(trimmed.to_string());
        }
    }
    let default_url = options
        .default_channel_index_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| github_default_channel_index_url(repo), str::to_string);
    if seen.insert(default_url.clone()) {
        urls.push(default_url);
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
    let mut valid = Vec::new();
    let mut errors = Vec::new();

    for url in urls {
        let tx_clone = tx.clone();
        let client_clone = client.clone();
        let url_owned = url.clone();
        let expected_repo = expected_repo_key.to_string();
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
                let text = String::from_utf8(resp.bytes).map_err(|err| {
                    UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
                        "channel index response is not valid UTF-8: {err}"
                    )))
                })?;
                let index = parse_and_verify_channel_index(&text, verifier_clone.as_ref())?;
                let actual_repo = normalize_repo_key(&index.repo);
                if actual_repo != expected_repo {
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
            cache_update: Option<(String, Vec<ReleaseMetadata>)>,
        },
    }

    let race_cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<RaceOutcome>();

    // 途径 2：Stable 最新平台清单（经镜像池 + 原站并发竞速）
    {
        let tx_m = tx.clone();
        let client_m = client.clone();
        let url_m = latest_manifest_url.to_string();
        let repo_m = repo.to_string();
        let plat_m = target_platform.to_string();
        let ver_m = current_version.map(ToOwned::to_owned);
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
        let repo_a = repo.to_string();
        let plat_a = target_platform.to_string();
        let ver_a = current_version.map(ToOwned::to_owned);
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
    let mut errors = Vec::new();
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
                    api_cache.insert(api_url.to_string(), etag, releases);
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

type ApiEtagSnapshot = (String, Vec<ReleaseMetadata>);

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
        let parsed = match parse_github_releases_json(repo, &text) {
            Ok(parsed) => parsed,
            Err(err) => return (Err(UpdaterError::CoreUpdate(err)), None),
        };
        let update = resp.etag.map(|etag| (etag, parsed.clone()));
        (parsed, false, update)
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;
    use crate::network::mirror::{
        MirrorHealthTier, MirrorRoutingMode, MirrorRuleMode, UrlMirrorRule,
    };
    use crate::network::profile::SharedNetworkProfile;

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
}
