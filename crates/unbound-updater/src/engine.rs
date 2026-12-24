//! 单槽防重入增量更新协调器（[`UpdateCoordinator`]）。
//!
//! 基于 `pengj-updater` 增量清单协议（Schema v1）与纯 Rust 二进制差分引擎（`pengj-delta-v1`）实现：
//! - **严格单槽互斥**：任何时刻最多存在 1 个在途更新任务，重复请求直接返回
//!   [`UpdaterError::AlreadyInProgress`]；暂停、取消或结束时通过终结回调可靠释放槽位，零僵尸残留；
//! - **四级确定性增量下载链**：
//!   1. 拉取平台增量清单 `update-manifest-<target>.json` 并执行 SHA-256 + 可选 Ed25519 验签；
//!   2. 哈希一致的 `immutable` 组件与未变更文件 100% 走 `Skip`；
//!   3. 变更文件优先 `ApplyDelta`（`.pjdelta`），差分失败或校验不通过自动回退单文件归档（`.pjlz` / raw）；
//!   4. 增量清单不可用时兜底整包下载解压，并显式排除 `.portable` 标记文件；
//! - **缓存与暂存分离 + 断点续传**：所有下载制品持久化写入 `updates/downloads/<version>/`（含 `.part`
//!   与 `.part.meta.json`），暂停或失败重试时绝不清空该缓存目录；校验通过后写入隔离暂存目录
//!   `updates/staging/<version>/`，仅原子落盘 `updates/pending-update.json` 并转入
//!   [`CoordinatorPhase::ReadyToRestart`]，绝不提前拉起外部更新器。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use unbound_updater_core::{
    ArchiveExtractor, ChecksumVerifier, DEFAULT_MAX_OUTPUT_BYTES, ManifestSignatureVerifier,
    PlanAction, ReleaseChannel, SemVer, SystemArchiveExtractor, UpdateError, UpdateManifest,
    UpdatePlan, apply_delta, decompress_bytes, is_safe_relative_path, parse_github_releases_json,
    plan_update, sha256_file, sha256_file_and_len, sha256_hex, verify_sha256,
};

use crate::discovery::{
    DiscoveredRelease, DiscoveryHighWaterStore, MultiSourceDiscoveryOptions,
    discover_github_release as discover_github_release_via_client,
    discover_release_multi_source as discover_release_multi_source_via_client,
    github_releases_api_url, select_ready_release_for_platform,
};

use crate::error::{UpdaterError, UpdaterResult};
use crate::handoff::{
    DEFAULT_HANDOFF_TTL_SECS, DEFAULT_UPDATER_LOG_FILE_NAME, ExternalUpdaterLaunchPlan,
    HANDOFF_SCHEMA_VERSION, InstallCapability, PORTABLE_MARKER_FILE_NAME, PendingUpdateHandoff,
    ProcessLauncher, STAGED_MANIFEST_FILE_NAME, StagedReplacementEntry, StagedTransactionManifest,
    commit_and_launch_updater, current_unix_secs, detect_install_capability, run_exit_handoff,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::local_package::{
    LocalPackageStageReport, LocalPackageStageRequest, inspect_and_verify_local_package,
};
use crate::network::mirror::{MirrorHealthTracker, build_rewrite_candidates_with_health};
use crate::network::profile::{
    ResolvedDownloadConcurrency, SharedNetworkProfile, read_file_bounded_no_symlink,
};
use crate::network::transport::{
    DEFAULT_MIN_CHUNKED_BYTES, DownloadChunkCallback, FileDownloadResponse,
    GlobalConcurrencyBudget, HttpDownloadResponse, MAX_DOWNLOAD_CONNECTIONS, MirrorHttpClient,
    MirrorRequestOptions, ResumableDownloadRequest, RetryPolicy, part_file_path,
};
use crate::progress::{
    DominantSourceTracker, SessionSpeedTracker, ThrottledProgressReporter, UpdateProgressPhase,
    UpdateProgressSnapshot,
};

/// 增量更新多文件并发下载默认线程数。
pub const DEFAULT_MAX_CONCURRENT_FILES: usize = 4;

/// 增量更新多文件并发下载最大线程数上限。
pub const MAX_CONCURRENT_FILES: usize = 8;

/// 已验签清单内存缓存默认固定 TTL（15 分钟，命中不续命）。
pub const DEFAULT_MANIFEST_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// 已验签清单内存缓存最大条目数（超出时按 `verified_at` 淘汰最旧条目）。
const MANIFEST_CACHE_MAX_ENTRIES: usize = 8;

/// 制品下载抽象接缝（生产环境绑定 [`MirrorHttpClient`]，单测可注入内存/回环桩实现零外网确定性验证）。
pub trait ArtifactFetcher: Send + Sync {
    /// 下载公开只读更新制品并返回字节与命中的镜像名。
    fn fetch_bytes(
        &self,
        url: &str,
        cancel_flag: Option<Arc<AtomicBool>>,
        on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse>;

    /// 将公开只读更新制品流式落盘至指定路径（支持 HTTP `Range` 磁盘断点续传与缓存复用）。
    ///
    /// 默认实现兼容仅实现 `fetch_bytes` 的轻量测试桩；生产环境 [`MirrorArtifactFetcher`]
    /// 直接委托给 [`MirrorHttpClient::download_to_file_resumable`]。
    fn download_to_file_resumable(
        &self,
        url: &str,
        req: &ResumableDownloadRequest,
        mut on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<FileDownloadResponse> {
        if req
            .options
            .cancel_flag
            .as_deref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            return Err(UpdaterError::Cancelled);
        }
        if req
            .options
            .pause_flag
            .as_deref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            return Err(UpdaterError::Paused);
        }

        if let Some(parent) = req.dest_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // 若目标缓存文件已存在且哈希一致，流式校验后直接复用（避免整文件读入内存）
        if req.dest_path.is_file()
            && let Some(ref expected) = req.expected_sha256
            && let Ok((actual, len)) = sha256_file_and_len(&req.dest_path)
            && actual.eq_ignore_ascii_case(expected.trim())
        {
            if let Some(cb) = on_chunk.as_mut() {
                cb(len, Some(len), None);
            }
            return Ok(FileDownloadResponse {
                dest_path: req.dest_path.clone(),
                total_bytes: len,
                sha256: actual,
                status_code: 200,
                final_url: url.to_string(),
                active_mirror_name: None,
                resumed_from_part: false,
                retry_count: 0,
            });
        }

        let resp = self.fetch_bytes(url, req.options.cancel_flag.clone(), on_chunk)?;
        if req
            .options
            .pause_flag
            .as_deref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
        {
            return Err(UpdaterError::Paused);
        }
        if let Some(ref expected) = req.expected_sha256 {
            verify_sha256(url, &resp.bytes, expected)?;
        }
        let actual_sha = sha256_hex(&resp.bytes);
        let len = resp.bytes.len() as u64;
        fs::write(&req.dest_path, &resp.bytes)?;
        Ok(FileDownloadResponse {
            dest_path: req.dest_path.clone(),
            total_bytes: len,
            sha256: actual_sha,
            status_code: resp.status_code,
            final_url: resp.final_url,
            active_mirror_name: resp.active_mirror_name,
            resumed_from_part: false,
            retry_count: 0,
        })
    }

    /// 返回当前生效的共享网络档案与会话镜像健康跟踪器（供推导手动下载镜像直链）。
    ///
    /// 默认返回 `None`；[`MirrorArtifactFetcher`] 会返回底层 [`MirrorHttpClient`] 持有的上下文。
    fn mirror_routing_context(
        &self,
    ) -> Option<(
        &SharedNetworkProfile,
        Option<Arc<Mutex<MirrorHealthTracker>>>,
    )> {
        None
    }

    /// 查询 GitHub Releases 列表并筛选当前平台清单资产已真实上传的最高版本。
    ///
    /// 默认实现通过 `fetch_bytes` 请求 GitHub Releases API 并解析资产列表（便于离线测试桩复用）；
    /// 生产实现 [`MirrorArtifactFetcher`] 会直接调用禁用下载镜像重写的 [`MirrorHttpClient`] 与 `ETag` 缓存。
    fn discover_github_release(
        &self,
        repo: &str,
        channel: ReleaseChannel,
        target_platform: &str,
        current_version: Option<&str>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> UpdaterResult<Option<DiscoveredRelease>> {
        let api_url = github_releases_api_url(repo);
        let resp = self.fetch_bytes(&api_url, cancel_flag, None)?;
        let raw_json = String::from_utf8(resp.bytes).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
                "GitHub releases response is not valid UTF-8: {err}"
            )))
        })?;
        let releases =
            parse_github_releases_json(repo, &raw_json).map_err(UpdaterError::CoreUpdate)?;
        select_ready_release_for_platform(
            repo,
            &releases,
            channel,
            target_platform,
            current_version,
        )
    }

    /// 按多途径仲裁策略发现可用版本。
    ///
    /// 默认实现回退到 [`Self::discover_github_release`]（兼容既有测试桩）；
    /// 生产实现 [`MirrorArtifactFetcher`] 会并发查询静态通道索引、`Stable` 最新清单兜底与 GitHub API。
    fn discover_release_multi_source(
        &self,
        options: &MultiSourceDiscoveryOptions,
    ) -> UpdaterResult<Option<DiscoveredRelease>> {
        self.discover_github_release(
            &options.repo,
            options.channel,
            &options.target_platform,
            options.current_version.as_deref(),
            options.cancel_flag.clone(),
        )
    }
}

/// 基于 [`MirrorHttpClient`] 的生产级制品下载适配器（默认开启公开只读镜像重写与磁盘断点续传）。
#[derive(Debug, Clone)]
pub struct MirrorArtifactFetcher {
    client: MirrorHttpClient,
}

impl MirrorArtifactFetcher {
    /// 使用共享网络传输客户端构造制品下载器。
    #[must_use]
    pub fn new(client: MirrorHttpClient) -> Self {
        Self { client }
    }

    /// 返回底层共享网络传输客户端引用。
    #[must_use]
    pub fn client(&self) -> &MirrorHttpClient {
        &self.client
    }
}

impl ArtifactFetcher for MirrorArtifactFetcher {
    fn fetch_bytes(
        &self,
        url: &str,
        cancel_flag: Option<Arc<AtomicBool>>,
        on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        let mut opts = MirrorRequestOptions::public_read_only();
        opts.cancel_flag = cancel_flag;
        self.client.get_bytes(url, &opts, on_chunk)
    }

    fn download_to_file_resumable(
        &self,
        url: &str,
        req: &ResumableDownloadRequest,
        on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<FileDownloadResponse> {
        self.client.download_to_file_resumable(url, req, on_chunk)
    }

    fn mirror_routing_context(
        &self,
    ) -> Option<(
        &SharedNetworkProfile,
        Option<Arc<Mutex<MirrorHealthTracker>>>,
    )> {
        Some((self.client.profile(), Some(self.client.health_tracker())))
    }

    fn discover_github_release(
        &self,
        repo: &str,
        channel: ReleaseChannel,
        target_platform: &str,
        current_version: Option<&str>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> UpdaterResult<Option<DiscoveredRelease>> {
        discover_github_release_via_client(
            &self.client,
            repo,
            channel,
            target_platform,
            current_version,
            cancel_flag,
        )
    }

    fn discover_release_multi_source(
        &self,
        options: &MultiSourceDiscoveryOptions,
    ) -> UpdaterResult<Option<DiscoveredRelease>> {
        discover_release_multi_source_via_client(&self.client, options)
    }
}

/// 返回指定版本的持久化下载缓存目录（`updates/downloads/<version>/`）。
///
/// 暂停或失败重试时绝不清空该目录，确保 `.part` 断点与已校验完成的增量制品可跨次续传。
#[must_use]
pub fn version_downloads_dir(updates_dir: &Path, version: &str) -> PathBuf {
    updates_dir.join("downloads").join(version)
}

/// 返回指定版本的隔离暂存目录（`updates/staging/<version>/`）。
#[must_use]
pub fn version_staging_dir(updates_dir: &Path, version: &str) -> PathBuf {
    updates_dir.join("staging").join(version)
}

/// 从整包下载 URL 中提取安全单段归档文件名（剥离 `?query` / `#fragment`，拒绝目录穿越、
/// 反斜杠、控制字符与 Windows 保留设备名；非法时回退默认安全名 `full-package.tar.gz`）。
fn sanitize_full_package_archive_name(url: &str) -> &str {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let candidate = without_query.rsplit('/').next().unwrap_or("");
    if !candidate.is_empty()
        && !candidate.contains('\\')
        && !candidate.contains('/')
        && is_safe_relative_path(candidate)
    {
        candidate
    } else {
        "full-package.tar.gz"
    }
}

/// 以不跟随符号链接的方式重建隔离暂存目录，防止符号链接劫持删改外部目录。
fn recreate_clean_staging_dir(staging_dir: &Path) -> UpdaterResult<()> {
    match fs::symlink_metadata(staging_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(format!(
                    "refusing to clean symlink staging directory `{}`",
                    staging_dir.display()
                ))));
            }
            if meta.file_type().is_dir() {
                fs::remove_dir_all(staging_dir)?;
            } else {
                fs::remove_file(staging_dir)?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(UpdaterError::Io(err)),
    }
    fs::create_dir_all(staging_dir)?;
    Ok(())
}

/// 增量下载体积与节省流量统计（供 UI 展示）。
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateDeltaMetrics {
    /// 本次预计或实际需要下载的字节数。
    pub download_bytes: u64,
    /// 等效整包体积（字节）。
    pub full_package_bytes: u64,
    /// 相比整包节省的字节数。
    pub saved_bytes: u64,
    /// 节省比例（`0.0..=1.0`）。
    pub savings_ratio: f64,
    /// 跳过的未变更文件/组件数。
    pub skipped_components: u32,
    /// 是否走了增量更新主路径（整包兜底时为 `false`）。
    pub is_incremental: bool,
}

impl UpdateDeltaMetrics {
    /// 从 `pengj-updater` 规划摘要构造增量流量指标。
    #[must_use]
    pub fn from_plan(plan: &UpdatePlan, manifest: &UpdateManifest) -> Self {
        let full_package_bytes = manifest
            .full_package
            .as_ref()
            .map_or(plan.summary.full_equivalent_bytes, |pkg| pkg.size)
            .max(plan.summary.download_bytes);
        let download_bytes = plan.summary.download_bytes;
        let saved_bytes = full_package_bytes.saturating_sub(download_bytes);
        let savings_ratio = if full_package_bytes == 0 {
            0.0
        } else {
            (saved_bytes as f64 / full_package_bytes as f64).clamp(0.0, 1.0)
        };
        Self {
            download_bytes,
            full_package_bytes,
            saved_bytes,
            savings_ratio,
            skipped_components: plan.summary.skip_count as u32,
            is_incremental: true,
        }
    }
}

/// 整包兜底配置（仅当平台增量清单不可用时启用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullPackageFallback {
    /// 目标版本号。
    pub target_version: String,
    /// 整包下载 URL。
    pub url: String,
    /// 整包预期小写十六进制 SHA-256 摘要。
    pub expected_sha256: String,
    /// 整包字节大小（用于进度显示）。
    pub size: u64,
}

/// 更新检查与下载执行参数。
#[derive(Clone)]
pub struct IncrementalUpdateRequest {
    /// 平台标识（如 `windows-x64`、`linux-x64`），用于拼装 `update-manifest-<target>.json`。
    pub target_platform: String,
    /// 发布资产基址 URL（如 `https://example.org/releases/download/v2.0.0`），
    /// 若已提供 `manifest_url_override` 则优先使用显式地址。
    pub asset_base_url: String,
    /// 可选显式增量清单 URL（覆盖 `<asset_base_url>/update-manifest-<target>.json`）。
    pub manifest_url_override: Option<String>,
    /// 当前已安装版本号。
    pub current_version: String,
    /// 应用当前安装根目录（扫描本地文件哈希基线与最终更新目标目录）。
    pub app_dir: PathBuf,
    /// 更新工作目录（保存 `downloads/`、`staging/`、`pending-update.json` 与 `updater.log`）。
    pub updates_dir: PathBuf,
    /// 外部更新器可执行文件路径。
    pub updater_binary: PathBuf,
    /// 更新完成后重启的主程序路径。
    pub relaunch_exe: PathBuf,
    /// 可选 Ed25519 清单签名校验器（配置后强制验签）。
    pub signature_verifier: Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
    /// 当增量清单不可用时的可选整包兜底信息。
    pub full_package_fallback: Option<FullPackageFallback>,
    /// 多文件增量/单文件归档并发下载最大线程数（`0` 或未设置时按默认 [`DEFAULT_MAX_CONCURRENT_FILES`]）。
    pub max_concurrent_downloads: usize,
    /// 单文件多线程 HTTP `Range` 分片并发连接数（`0` 时按默认 [`DEFAULT_DOWNLOAD_CONNECTIONS`]）。
    pub max_connections_per_file: usize,
    /// 可选运行时下载并发策略（缺省读取 `SharedNetworkProfile.download.resolve_concurrency()`）。
    pub concurrency: Option<ResolvedDownloadConcurrency>,
    /// 可选 GitHub 仓库标识（`owner/repo`）；提供且未设 `manifest_url_override` 时，
    /// 先走资产真实存在发现，避免发版编译窗口期 404 误报。
    pub github_repo: Option<String>,
    /// 目标发布通道（[`ReleaseChannel::Stable`] 或 [`ReleaseChannel::Preview`]）。
    pub channel: ReleaseChannel,
    /// 宿主配置的自定义静态通道索引 URL 列表（走镜像池 + 直连，与仓库默认静态索引并发仲裁）。
    pub channel_index_urls: Vec<String>,
    /// 可选发现高水位线持久化文件路径（缺省落盘于 `updates_dir/discovery-high-water.json` 并按仓库隔离）。
    pub discovery_high_water_path: Option<PathBuf>,
}

impl std::fmt::Debug for IncrementalUpdateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncrementalUpdateRequest")
            .field("target_platform", &self.target_platform)
            .field("asset_base_url", &self.asset_base_url)
            .field("manifest_url_override", &self.manifest_url_override)
            .field("github_repo", &self.github_repo)
            .field("channel", &self.channel)
            .field("channel_index_urls", &self.channel_index_urls)
            .field("discovery_high_water_path", &self.discovery_high_water_path)
            .field("current_version", &self.current_version)
            .field("app_dir", &self.app_dir)
            .field("updates_dir", &self.updates_dir)
            .field("has_signature_verifier", &self.signature_verifier.is_some())
            .field("has_full_fallback", &self.full_package_fallback.is_some())
            .finish()
    }
}

impl IncrementalUpdateRequest {
    /// 拼装平台增量清单 URL（`update-manifest-<target>.json`）。
    #[must_use]
    pub fn manifest_url(&self) -> String {
        if let Some(ref explicit) = self.manifest_url_override {
            return explicit.clone();
        }
        format!(
            "{}/update-manifest-{}.json",
            self.asset_base_url.trim_end_matches('/'),
            self.target_platform
        )
    }
}

/// 在途任务终结状态（传给任务终结回调以清理外部 `TaskHud` 槽位，杜绝僵尸任务）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobTerminalState {
    /// 任务成功完成并转入下一状态。
    Completed,
    /// 任务被主动暂停并保留断点缓存。
    Paused,
    /// 任务被显式取消。
    Cancelled,
    /// 任务因错误终止。
    Failed,
}

/// 协调器当前生命周期状态机。
#[derive(Debug, Clone, PartialEq)]
pub enum CoordinatorPhase {
    /// 空闲态。
    Idle,
    /// 当前已是最新版本。
    UpToDate,
    /// 正在检查远端清单。
    Checking {
        /// 当前在途任务 ID。
        job_id: u64,
    },
    /// 正在下载增量补丁或归档。
    Downloading {
        /// 当前在途任务 ID。
        job_id: u64,
        /// 目标版本号。
        target_version: String,
    },
    /// 下载已暂停（保留 `.part` 与版本下载缓存目录，支持从断点恢复继续）。
    Paused {
        /// 目标版本号。
        target_version: String,
        /// 已下载字节数。
        downloaded_bytes: u64,
        /// 预期总字节数（未知时为 `None`）。
        total_bytes: Option<u64>,
        /// 暂停前命中的镜像规则名称（直连原站时为 `None`）。
        active_mirror_name: Option<String>,
    },
    /// 正在校验哈希与签名。
    Verifying {
        /// 当前在途任务 ID。
        job_id: u64,
        /// 目标版本号。
        target_version: String,
    },
    /// 正在写入隔离暂存目录。
    Staging {
        /// 当前在途任务 ID。
        job_id: u64,
        /// 目标版本号。
        target_version: String,
    },
    /// 隔离暂存与事务落盘已完成，等待显式调用 `commit_and_restart()` 或退出钩子交接。
    ReadyToRestart {
        /// 目标版本号。
        target_version: String,
        /// 是否需要 UAC 提权。
        requires_elevation: bool,
        /// 已落盘的待应用更新事务。
        handoff: Box<PendingUpdateHandoff>,
    },
    /// 更新失败（保留诊断摘要、网络故障标志与可续传上下文）。
    Failed {
        /// 失败摘要。
        summary: String,
        /// 是否属于网络故障。
        is_network_related: bool,
        /// 是否存在可续传上下文（已进入下载阶段并保留版本下载缓存目录）。
        can_resume: bool,
        /// 本次任务累计执行的重试次数。
        retry_count: u32,
        /// 失败前命中的镜像规则名称（直连原站时为 `None`）。
        active_mirror_name: Option<String>,
    },
    /// 更新已被显式取消（放弃在途任务并释放单槽互斥锁）。
    Cancelled,
}

impl CoordinatorPhase {
    /// 当前是否处于忙碌不可重入状态。
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking { .. }
                | Self::Downloading { .. }
                | Self::Verifying { .. }
                | Self::Staging { .. }
        )
    }
}

/// 手动下载链接集合（供设置页提供镜像直链、官方原站直链与 Release 页面入口）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDownloadLinks {
    /// 当前生效的镜像直链（仅在共享网络档案存在匹配且启用的镜像规则时填充）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_url: Option<String>,
    /// 官方原站整包直链（例如 GitHub Release 资产 URL）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_url: Option<String>,
    /// 对应的 Release 详情页面 URL。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_page_url: Option<String>,
}

impl UpdateDownloadLinks {
    /// 是否至少包含一条可展示或打开的手动下载链接。
    #[must_use]
    pub fn has_any(&self) -> bool {
        self.mirror_url.is_some() || self.direct_url.is_some() || self.release_page_url.is_some()
    }

    /// 根据官方直链、共享网络档案与会话镜像健康状态推导三联手动下载链接。
    ///
    /// 若档案中无启用且匹配的镜像规则，`mirror_url` 严格保持为 `None`（绝不伪造镜像链接）。
    #[must_use]
    pub fn from_direct_url(
        direct_url: Option<&str>,
        profile: Option<&SharedNetworkProfile>,
        health: Option<&MirrorHealthTracker>,
        release_page_url: Option<&str>,
    ) -> Self {
        let normalized_direct = direct_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let mirror_url = normalized_direct.as_deref().and_then(|direct| {
            let prof = profile?;
            let parsed = Url::parse(direct).ok()?;
            let attempted = HashSet::new();
            let candidates = build_rewrite_candidates_with_health(
                &prof.mirror_rules,
                &parsed,
                &attempted,
                health,
            );
            candidates
                .into_iter()
                .next()
                .map(|cand| cand.rewritten_url.to_string())
        });

        let resolved_release_page = release_page_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                normalized_direct
                    .as_deref()
                    .and_then(derive_github_release_page_url)
            });

        Self {
            mirror_url,
            direct_url: normalized_direct,
            release_page_url: resolved_release_page,
        }
    }
}

/// 从 GitHub Release 资产直链自动推导对应的 Release 详情页 URL。
///
/// 例如将 `https://github.com/org/repo/releases/download/v2.0.0/app.zip`
/// 推导为 `https://github.com/org/repo/releases/tag/v2.0.0`；非 GitHub Release 链接返回 `None`。
#[must_use]
pub fn derive_github_release_page_url(asset_url: &str) -> Option<String> {
    let parsed = Url::parse(asset_url.trim()).ok()?;
    let host = parsed.host_str()?;
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.len() >= 5 && segments[2] == "releases" && segments[3] == "download" {
        return Some(format!(
            "https://github.com/{}/{}/releases/tag/{}",
            segments[0], segments[1], segments[4]
        ));
    }
    if segments.len() >= 5 && segments[2] == "releases" && segments[3] == "tag" {
        return Some(format!(
            "https://github.com/{}/{}/releases/tag/{}",
            segments[0], segments[1], segments[4]
        ));
    }
    None
}

/// 增量更新预检报告（不写入磁盘，供 UI 展示增量体积、节省流量与手动下载链接）。
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateCheckSummary {
    /// 目标版本号。
    pub target_version: String,
    /// 远端发布时间（RFC 3339）。
    pub published_at: String,
    /// 是否需要更新。
    pub update_available: bool,
    /// 增量下载字节与节省统计。
    pub delta: UpdateDeltaMetrics,
    /// 当前安装目录权限形态。
    pub install_capability: InstallCapability,
    /// 手动下载链接集合（镜像直链 / 原站直链 / Release 页面）。
    pub download_links: UpdateDownloadLinks,
    /// 可选最低薄启动器版本要求（来自清单 `min_launcher_version`）。
    pub min_launcher_version: Option<String>,
    /// 可选版本发布说明（优先取清单 `release_notes`，缺省回退 GitHub Release `body`）。
    pub release_notes: Option<String>,
}

/// 隔离暂存与延迟重启就绪报告。
#[derive(Debug, Clone, PartialEq)]
pub struct StagedUpdateReport {
    /// 目标版本号。
    pub target_version: String,
    /// 实际下载字节与节省统计。
    pub delta: UpdateDeltaMetrics,
    /// 走差分还原成功的相对路径列表。
    pub delta_applied_paths: Vec<String>,
    /// 差分失败自动回退单文件归档的路径列表。
    pub fallback_single_file_paths: Vec<String>,
    /// 直接下载单文件归档的路径列表。
    pub full_file_downloaded_paths: Vec<String>,
    /// 跳过的未变更文件数。
    pub skipped_count: usize,
    /// 隔离暂存目录路径。
    pub staging_dir: PathBuf,
    /// 已原子落盘的延迟重启交接事务。
    pub handoff: PendingUpdateHandoff,
}

/// 单槽在途任务句柄（供调用方暂停、取消或查询在途任务 ID）。
#[derive(Debug, Clone)]
pub struct ActiveJobHandle {
    /// 唯一任务 ID。
    pub job_id: u64,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    retry_counter: Arc<AtomicU32>,
}

impl ActiveJobHandle {
    /// 请求取消当前任务。
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }

    /// 检查是否已收到取消请求。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }

    /// 请求暂停当前任务（保留 `.part` 与版本下载缓存以支持断点继续）。
    pub fn pause(&self) {
        self.pause_flag.store(true, Ordering::SeqCst);
    }

    /// 检查是否已收到暂停请求。
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.pause_flag.load(Ordering::SeqCst)
    }

    /// 返回当前任务已累计执行的重试次数。
    #[must_use]
    pub fn retry_count(&self) -> u32 {
        self.retry_counter.load(Ordering::Relaxed)
    }
}

type FinalizeCallback = Box<dyn FnOnce(u64, JobTerminalState) + Send>;

#[derive(Debug, Clone, Default)]
struct JobProgressContext {
    target_version: String,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    active_mirror_name: Option<String>,
    can_resume: bool,
}

struct ActiveJobSlot {
    job_id: u64,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    retry_counter: Arc<AtomicU32>,
    progress_ctx: JobProgressContext,
    on_finalize: Option<FinalizeCallback>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManifestCacheKey {
    channel: ReleaseChannel,
    current_version: String,
    target_platform: String,
    github_repo: Option<String>,
    asset_base_url: String,
    manifest_url_override: Option<String>,
    channel_index_urls: Vec<String>,
    discovery_high_water_path: Option<PathBuf>,
}

impl ManifestCacheKey {
    fn from_request(req: &IncrementalUpdateRequest) -> Self {
        Self {
            channel: req.channel,
            current_version: req.current_version.clone(),
            target_platform: req.target_platform.clone(),
            github_repo: req
                .github_repo
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            asset_base_url: req.asset_base_url.trim_end_matches('/').to_string(),
            manifest_url_override: req
                .manifest_url_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            channel_index_urls: req.channel_index_urls.clone(),
            discovery_high_water_path: req.discovery_high_water_path.clone(),
        }
    }
}

fn verifiers_match(
    lhs: &Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
    rhs: &Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
) -> bool {
    match (lhs, rhs) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

struct CachedManifestEntry {
    key: ManifestCacheKey,
    verifier: Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
    effective_asset_base_url: String,
    effective_manifest_url_override: Option<String>,
    manifest: UpdateManifest,
    verified_at: Instant,
}

/// 进程内有界、固定 TTL 的已验签清单内存缓存（命中不续命）。
struct VerifiedManifestCache {
    ttl: Duration,
    max_entries: usize,
    entries: Vec<CachedManifestEntry>,
}

impl VerifiedManifestCache {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries,
            entries: Vec::new(),
        }
    }

    fn set_ttl(&mut self, ttl: Duration) {
        self.ttl = ttl;
        if ttl.is_zero() {
            self.entries.clear();
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn prune_expired(&mut self, now: Instant) {
        if self.ttl.is_zero() {
            self.entries.clear();
            return;
        }
        let ttl = self.ttl;
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.verified_at) < ttl);
    }

    fn peek(
        &mut self,
        req: &IncrementalUpdateRequest,
        now: Instant,
    ) -> Option<(IncrementalUpdateRequest, UpdateManifest)> {
        if self.ttl.is_zero() {
            return None;
        }
        self.prune_expired(now);
        let key = ManifestCacheKey::from_request(req);
        let entry = self.entries.iter().find(|entry| {
            entry.key == key && verifiers_match(&entry.verifier, &req.signature_verifier)
        })?;
        // 保留调用方最新的运行时目录与并发策略，仅复用已验签解析出的远端清单定位信息
        let mut effective_req = req.clone();
        effective_req.asset_base_url = entry.effective_asset_base_url.clone();
        effective_req.manifest_url_override = entry.effective_manifest_url_override.clone();
        Some((effective_req, entry.manifest.clone()))
    }

    fn insert(
        &mut self,
        req: &IncrementalUpdateRequest,
        effective_req: &IncrementalUpdateRequest,
        manifest: &UpdateManifest,
        now: Instant,
    ) {
        if self.ttl.is_zero() || self.max_entries == 0 {
            return;
        }
        self.prune_expired(now);
        let key = ManifestCacheKey::from_request(req);
        // 同一键与同一验签器实例存在旧记录时先移除，确保仅保留最新一次远端验签时刻
        self.entries.retain(|entry| {
            !(entry.key == key && verifiers_match(&entry.verifier, &req.signature_verifier))
        });
        while self.entries.len() >= self.max_entries {
            if let Some((oldest_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.verified_at)
            {
                self.entries.remove(oldest_idx);
            } else {
                break;
            }
        }
        self.entries.push(CachedManifestEntry {
            key,
            verifier: req.signature_verifier.clone(),
            effective_asset_base_url: effective_req.asset_base_url.clone(),
            effective_manifest_url_override: effective_req.manifest_url_override.clone(),
            manifest: manifest.clone(),
            verified_at: now,
        });
    }

    fn invalidate_key(&mut self, req: &IncrementalUpdateRequest) {
        let key = ManifestCacheKey::from_request(req);
        self.entries.retain(|entry| entry.key != key);
    }
}

struct CoordinatorInner {
    active_job: Option<ActiveJobSlot>,
    phase: CoordinatorPhase,
    pending_handoff: Option<PendingUpdateHandoff>,
    manifest_cache: VerifiedManifestCache,
}

/// 严格单槽互斥的增量更新协调器。
pub struct UpdateCoordinator {
    next_job_id: AtomicU64,
    inner: Arc<Mutex<CoordinatorInner>>,
    reporter: ThrottledProgressReporter,
}

impl std::fmt::Debug for UpdateCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateCoordinator")
            .field("phase", &self.phase())
            .finish()
    }
}

impl Default for UpdateCoordinator {
    fn default() -> Self {
        Self::new(ThrottledProgressReporter::noop())
    }
}

impl UpdateCoordinator {
    /// 构造绑定节流进度上报器的增量更新协调器。
    #[must_use]
    pub fn new(reporter: ThrottledProgressReporter) -> Self {
        Self {
            next_job_id: AtomicU64::new(1),
            inner: Arc::new(Mutex::new(CoordinatorInner {
                active_job: None,
                phase: CoordinatorPhase::Idle,
                pending_handoff: None,
                manifest_cache: VerifiedManifestCache::new(
                    DEFAULT_MANIFEST_CACHE_TTL,
                    MANIFEST_CACHE_MAX_ENTRIES,
                ),
            })),
            reporter,
        }
    }

    /// 配置已验签清单内存缓存的固定 TTL（命中不续命；传 [`Duration::ZERO`] 禁用缓存）。
    #[must_use]
    pub fn with_manifest_cache_ttl(self, ttl: Duration) -> Self {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .manifest_cache
            .set_ttl(ttl);
        self
    }

    /// 显式清空已验签清单内存缓存（例如宿主切换更新渠道时调用）。
    pub fn invalidate_manifest_cache(&self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .manifest_cache
            .clear();
    }

    fn peek_manifest_cache(
        &self,
        req: &IncrementalUpdateRequest,
    ) -> Option<(IncrementalUpdateRequest, UpdateManifest)> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .manifest_cache
            .peek(req, Instant::now())
    }

    fn store_manifest_cache(
        &self,
        req: &IncrementalUpdateRequest,
        effective_req: &IncrementalUpdateRequest,
        manifest: &UpdateManifest,
    ) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .manifest_cache
            .insert(req, effective_req, manifest, Instant::now());
    }

    fn invalidate_manifest_cache_for_request(&self, req: &IncrementalUpdateRequest) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .manifest_cache
            .invalidate_key(req);
    }

    /// 获取当前状态机阶段快照。
    #[must_use]
    pub fn phase(&self) -> CoordinatorPhase {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .phase
            .clone()
    }

    /// 是否存在在途任务。
    #[must_use]
    pub fn is_busy(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active_job.is_some() || guard.phase.is_busy()
    }

    /// 获取当前已就绪的待应用更新事务（若有）。
    #[must_use]
    pub fn pending_handoff(&self) -> Option<PendingUpdateHandoff> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_handoff
            .clone()
    }

    /// 尝试占用唯一在途槽位；若已有任务运行中，幂等拒绝并返回 [`UpdaterError::AlreadyInProgress`]。
    pub fn try_acquire_slot(
        &self,
        initial_phase_builder: impl FnOnce(u64) -> CoordinatorPhase,
        on_finalize: Option<FinalizeCallback>,
    ) -> UpdaterResult<ActiveJobHandle> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref existing) = guard.active_job {
            return Err(UpdaterError::AlreadyInProgress {
                active_job_id: existing.job_id,
            });
        }
        let job_id = self.next_job_id.fetch_add(1, Ordering::SeqCst);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let pause_flag = Arc::new(AtomicBool::new(false));
        let retry_counter = Arc::new(AtomicU32::new(0));
        guard.phase = initial_phase_builder(job_id);
        guard.active_job = Some(ActiveJobSlot {
            job_id,
            cancel_flag: Arc::clone(&cancel_flag),
            pause_flag: Arc::clone(&pause_flag),
            retry_counter: Arc::clone(&retry_counter),
            progress_ctx: JobProgressContext::default(),
            on_finalize,
        });
        Ok(ActiveJobHandle {
            job_id,
            cancel_flag,
            pause_flag,
            retry_counter,
        })
    }

    /// 主动暂停当前在途任务，保留 `.part` 与版本下载缓存目录，并释放单槽互斥锁以便后续继续下载。
    ///
    /// 返回被暂停的任务 ID（若当前无在途任务则返回 `None`）。
    pub fn pause_active(&self) -> Option<u64> {
        let (paused_id, ctx, callback) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut slot = guard.active_job.take()?;
            slot.pause_flag.store(true, Ordering::SeqCst);
            let ctx = slot.progress_ctx.clone();
            guard.phase = CoordinatorPhase::Paused {
                target_version: ctx.target_version.clone(),
                downloaded_bytes: ctx.downloaded_bytes,
                total_bytes: ctx.total_bytes,
                active_mirror_name: ctx.active_mirror_name.clone(),
            };
            (slot.job_id, ctx, slot.on_finalize.take())
        };

        if let Some(cb) = callback {
            cb(paused_id, JobTerminalState::Paused);
        }
        self.reporter.report(UpdateProgressSnapshot::new(
            paused_id,
            UpdateProgressPhase::Paused,
            ctx.downloaded_bytes,
            ctx.total_bytes,
            0,
            "update paused",
            ctx.active_mirror_name,
        ));
        Some(paused_id)
    }

    /// 取消当前在途任务，并立即对旧 `job_id` 触发终结回调、释放单槽互斥锁。
    ///
    /// 返回被取消的旧任务 ID（若当前无在途任务则返回 `None`）。
    pub fn cancel_active(&self) -> Option<u64> {
        let (cancelled_id, callback) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut slot = guard.active_job.take()?;
            slot.cancel_flag.store(true, Ordering::SeqCst);
            guard.phase = CoordinatorPhase::Cancelled;
            (slot.job_id, slot.on_finalize.take())
        };

        if let Some(cb) = callback {
            cb(cancelled_id, JobTerminalState::Cancelled);
        }
        self.reporter.report(UpdateProgressSnapshot::new(
            cancelled_id,
            UpdateProgressPhase::Cancelled,
            0,
            None,
            0,
            "update cancelled",
            None,
        ));
        Some(cancelled_id)
    }

    fn update_job_context(
        &self,
        job_id: u64,
        target_version: Option<&str>,
        downloaded_bytes: Option<u64>,
        total_bytes: Option<Option<u64>>,
        active_mirror_name: Option<Option<String>>,
        can_resume: Option<bool>,
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref mut slot) = guard.active_job
            && slot.job_id == job_id
        {
            if let Some(ver) = target_version {
                slot.progress_ctx.target_version = ver.to_string();
            }
            if let Some(done) = downloaded_bytes {
                slot.progress_ctx.downloaded_bytes = done;
            }
            if let Some(total) = total_bytes {
                slot.progress_ctx.total_bytes = total;
            }
            if let Some(mirror) = active_mirror_name {
                slot.progress_ctx.active_mirror_name = mirror;
            }
            if let Some(resumable) = can_resume {
                slot.progress_ctx.can_resume = resumable;
            }
        }
    }

    fn snapshot_job_context(&self, job_id: u64) -> (JobProgressContext, u32) {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref slot) = guard.active_job
            && slot.job_id == job_id
        {
            return (
                slot.progress_ctx.clone(),
                slot.retry_counter.load(Ordering::Relaxed),
            );
        }
        (JobProgressContext::default(), 0)
    }

    fn release_slot(&self, job_id: u64, next_phase: CoordinatorPhase, terminal: JobTerminalState) {
        let callback = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let matched = guard
                .active_job
                .as_ref()
                .is_some_and(|slot| slot.job_id == job_id);
            let cb = if matched {
                guard
                    .active_job
                    .take()
                    .and_then(|mut s| s.on_finalize.take())
            } else {
                None
            };
            if let CoordinatorPhase::ReadyToRestart { ref handoff, .. } = next_phase {
                guard.pending_handoff = Some(handoff.as_ref().clone());
            }
            // 若外部已先一步 cancel_active / pause_active 释放槽位并切换阶段，则保持外部状态不被覆盖
            if matched
                && !matches!(
                    guard.phase,
                    CoordinatorPhase::Cancelled | CoordinatorPhase::Paused { .. }
                )
            {
                guard.phase = next_phase;
            }
            cb
        };

        if let Some(cb) = callback {
            cb(job_id, terminal);
        }
    }

    fn set_phase_if_active(&self, job_id: u64, next_phase: CoordinatorPhase) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .active_job
            .as_ref()
            .is_some_and(|slot| slot.job_id == job_id)
        {
            guard.phase = next_phase;
        }
    }

    /// 仅检查远端增量清单并规划增量收益（不写入本地磁盘）。
    pub fn check_incremental_update(
        &self,
        fetcher: &dyn ArtifactFetcher,
        req: &IncrementalUpdateRequest,
        on_finalize: Option<FinalizeCallback>,
    ) -> UpdaterResult<UpdateCheckSummary> {
        let handle =
            self.try_acquire_slot(|job_id| CoordinatorPhase::Checking { job_id }, on_finalize)?;
        let job_id = handle.job_id;
        self.reporter.report(UpdateProgressSnapshot::new(
            job_id,
            UpdateProgressPhase::Checking,
            0,
            None,
            0,
            "fetching incremental update manifest",
            None,
        ));

        let result = (|| -> UpdaterResult<UpdateCheckSummary> {
            ensure_not_paused_or_cancelled(&handle)?;
            let resolved_discovery = match resolve_request_via_discovery(fetcher, req, &handle) {
                Ok(Some(resolved)) => resolved,
                Ok(None) => return Ok(build_up_to_date_summary(req)),
                Err(err) => {
                    if err.is_security_or_integrity_error() {
                        self.invalidate_manifest_cache_for_request(req);
                    }
                    return Err(err);
                }
            };
            let effective_req = resolved_discovery.request;
            let expected_manifest_sha256 = resolved_discovery.expected_manifest_sha256;
            let discovered_release_notes = resolved_discovery.release_notes;
            ensure_not_paused_or_cancelled(&handle)?;
            let manifest = match fetch_and_verify_manifest(
                fetcher,
                &effective_req,
                expected_manifest_sha256.as_deref(),
                &handle,
            ) {
                Ok(manifest) => manifest,
                // 清单拉取返回 HTTP 404 表示当前平台资产尚未就绪，静默返回 UpToDate 绝不报网络故障
                Err(err) if err.is_not_found() => return Ok(build_up_to_date_summary(req)),
                Err(err) => {
                    if err.is_security_or_integrity_error() {
                        self.invalidate_manifest_cache_for_request(req);
                    }
                    return Err(err);
                }
            };
            ensure_not_paused_or_cancelled(&handle)?;

            let plan = plan_update(&req.app_dir, &manifest, Some(&req.current_version))?;
            let delta = UpdateDeltaMetrics::from_plan(&plan, &manifest);
            let install_capability = detect_install_capability(&req.app_dir);
            let update_available = manifest.version != req.current_version
                || plan.summary.delta_count > 0
                || plan.summary.download_full_count > 0
                || plan.summary.remove_count > 0;

            if update_available {
                self.store_manifest_cache(req, &effective_req, &manifest);
            }

            let direct_pkg_url = manifest
                .full_package
                .as_ref()
                .map(|pkg| pkg.url.as_str())
                .or_else(|| req.full_package_fallback.as_ref().map(|f| f.url.as_str()));
            let download_links = match fetcher.mirror_routing_context() {
                Some((profile, Some(health_arc))) => {
                    let health_guard = health_arc
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    UpdateDownloadLinks::from_direct_url(
                        direct_pkg_url,
                        Some(profile),
                        Some(&health_guard),
                        None,
                    )
                }
                Some((profile, None)) => {
                    UpdateDownloadLinks::from_direct_url(direct_pkg_url, Some(profile), None, None)
                }
                None => UpdateDownloadLinks::from_direct_url(direct_pkg_url, None, None, None),
            };

            Ok(UpdateCheckSummary {
                target_version: manifest.version,
                published_at: manifest.published_at,
                update_available,
                delta,
                install_capability,
                download_links,
                min_launcher_version: manifest.min_launcher_version,
                release_notes: manifest.release_notes.or(discovered_release_notes),
            })
        })();

        match result {
            Ok(summary) => {
                let next_phase = if summary.update_available {
                    CoordinatorPhase::Idle
                } else {
                    CoordinatorPhase::UpToDate
                };
                if !summary.update_available {
                    self.reporter.report(UpdateProgressSnapshot::new(
                        job_id,
                        UpdateProgressPhase::UpToDate,
                        0,
                        Some(0),
                        0,
                        "already up to date",
                        None,
                    ));
                }
                self.release_slot(job_id, next_phase, JobTerminalState::Completed);
                Ok(summary)
            }
            Err(err) => {
                self.finish_with_error(&handle, &err);
                Err(err)
            }
        }
    }

    /// 执行四级增量下载、校验与隔离暂存，并原子落盘 `pending-update.json` 进入 `ReadyToRestart`。
    ///
    /// **安全契约**：本方法绝不提前 `spawn` 外部更新器进程；需在后续显式调用
    /// [`UpdateCoordinator::commit_and_restart`] 或宿主退出钩子 [`UpdateCoordinator::on_exit`] 时才拉起。
    pub fn stage_incremental_update(
        &self,
        fetcher: &dyn ArtifactFetcher,
        req: &IncrementalUpdateRequest,
        on_finalize: Option<FinalizeCallback>,
    ) -> UpdaterResult<StagedUpdateReport> {
        self.stage_incremental_update_with_extractor(
            fetcher,
            &SystemArchiveExtractor,
            req,
            on_finalize,
        )
    }

    /// 使用自定义归档解压器执行隔离暂存（便于离线单测覆盖整包兜底与 `.portable` 排除逻辑）。
    pub fn stage_incremental_update_with_extractor(
        &self,
        fetcher: &dyn ArtifactFetcher,
        extractor: &dyn ArchiveExtractor,
        req: &IncrementalUpdateRequest,
        on_finalize: Option<FinalizeCallback>,
    ) -> UpdaterResult<StagedUpdateReport> {
        let capability = detect_install_capability(&req.app_dir);
        if !capability.allows_in_place_update() {
            return Err(UpdaterError::ManagedReadOnlyInstall {
                target_dir: req.app_dir.to_string_lossy().into_owned(),
            });
        }

        // 在抢占单槽前仅做只读 peek：命中则直接以 Downloading 相位抢占，避免闪回 1 帧 Checking
        let cached_hit = self.peek_manifest_cache(req);
        let (handle, used_cache) = match cached_hit {
            Some((cached_effective_req, cached_manifest)) => {
                let target_version = cached_manifest.version.clone();
                let handle = self.try_acquire_slot(
                    |job_id| CoordinatorPhase::Downloading {
                        job_id,
                        target_version: target_version.clone(),
                    },
                    on_finalize,
                )?;
                (handle, Some((cached_effective_req, cached_manifest)))
            }
            None => {
                let handle = self.try_acquire_slot(
                    |job_id| CoordinatorPhase::Checking { job_id },
                    on_finalize,
                )?;
                self.reporter.report(UpdateProgressSnapshot::new(
                    handle.job_id,
                    UpdateProgressPhase::Checking,
                    0,
                    None,
                    0,
                    "fetching update manifest",
                    None,
                ));
                (handle, None)
            }
        };
        let job_id = handle.job_id;

        let run_full_discovery_and_stage = || -> UpdaterResult<StagedUpdateReport> {
            ensure_not_paused_or_cancelled(&handle)?;
            let resolved_discovery = match resolve_request_via_discovery(fetcher, req, &handle) {
                Ok(Some(resolved)) => resolved,
                Ok(None) => {
                    if let Some(ref fallback) = req.full_package_fallback {
                        return self.stage_from_full_package(
                            fetcher, extractor, req, fallback, capability, &handle,
                        );
                    }
                    return Err(UpdaterError::http_status(
                        format!(
                            "no asset-ready release found for platform `{}`",
                            req.target_platform
                        ),
                        404,
                    ));
                }
                Err(err) => {
                    if err.is_security_or_integrity_error() {
                        self.invalidate_manifest_cache_for_request(req);
                    }
                    return Err(err);
                }
            };
            let effective_req = resolved_discovery.request;
            let expected_manifest_sha256 = resolved_discovery.expected_manifest_sha256;
            ensure_not_paused_or_cancelled(&handle)?;
            match fetch_and_verify_manifest(
                fetcher,
                &effective_req,
                expected_manifest_sha256.as_deref(),
                &handle,
            ) {
                Ok(manifest) => {
                    self.store_manifest_cache(req, &effective_req, &manifest);
                    let stage_res = self.stage_from_manifest(
                        fetcher,
                        &effective_req,
                        &manifest,
                        capability,
                        &handle,
                    );
                    if let Err(ref stage_err) = stage_res
                        && stage_err.is_security_or_integrity_error()
                    {
                        self.invalidate_manifest_cache_for_request(req);
                    }
                    stage_res
                }
                Err(UpdaterError::Cancelled) => Err(UpdaterError::Cancelled),
                Err(UpdaterError::Paused) => Err(UpdaterError::Paused),
                Err(manifest_err) => {
                    // 安全与完整性错误（验签失败、版本降级、哈希不匹配、疑似劫持、非法清单）
                    // 一律 Fail-Closed，严禁回退至未签名的整包兜底，并失效同键缓存。
                    if manifest_err.is_security_or_integrity_error() {
                        self.invalidate_manifest_cache_for_request(req);
                        return Err(manifest_err);
                    }
                    // 仅当明确非安全错误（远端无增量清单 HTTP 404）且配置了整包兜底时才回退整包
                    if manifest_err.is_not_found()
                        && let Some(ref fallback) = req.full_package_fallback
                    {
                        self.stage_from_full_package(
                            fetcher, extractor, req, fallback, capability, &handle,
                        )
                    } else {
                        Err(manifest_err)
                    }
                }
            }
        };

        let result = (|| -> UpdaterResult<StagedUpdateReport> {
            if let Some((cached_effective_req, cached_manifest)) = used_cache {
                ensure_not_paused_or_cancelled(&handle)?;
                match self.stage_from_manifest(
                    fetcher,
                    &cached_effective_req,
                    &cached_manifest,
                    capability,
                    &handle,
                ) {
                    Ok(report) => Ok(report),
                    // 仅缓存命中路径在资产阶段遇 HTTP 404 时触发最多 1 次回退：
                    // 失效该键缓存 -> 切回 Checking 并上报 -> 重跑完整发现与清单验签。
                    Err(stage_err) if stage_err.is_not_found() => {
                        self.invalidate_manifest_cache_for_request(req);
                        self.set_phase_if_active(job_id, CoordinatorPhase::Checking { job_id });
                        self.reporter.report(UpdateProgressSnapshot::new(
                            job_id,
                            UpdateProgressPhase::Checking,
                            0,
                            None,
                            0,
                            "refreshing update manifest after missing asset",
                            None,
                        ));
                        run_full_discovery_and_stage()
                    }
                    Err(stage_err) => {
                        if stage_err.is_security_or_integrity_error() {
                            self.invalidate_manifest_cache_for_request(req);
                        }
                        Err(stage_err)
                    }
                }
            } else {
                run_full_discovery_and_stage()
            }
        })();

        match result {
            Ok(report) => {
                let next_phase = CoordinatorPhase::ReadyToRestart {
                    target_version: report.target_version.clone(),
                    requires_elevation: report.handoff.requires_elevation,
                    handoff: Box::new(report.handoff.clone()),
                };
                self.reporter.report(UpdateProgressSnapshot::new(
                    job_id,
                    UpdateProgressPhase::ReadyToRestart,
                    report.delta.download_bytes,
                    Some(report.delta.download_bytes),
                    0,
                    "staged and ready to restart",
                    None,
                ));
                self.release_slot(job_id, next_phase, JobTerminalState::Completed);
                Ok(report)
            }
            Err(err) => {
                self.finish_with_error(&handle, &err);
                Err(err)
            }
        }
    }

    fn stage_from_manifest(
        &self,
        fetcher: &dyn ArtifactFetcher,
        req: &IncrementalUpdateRequest,
        manifest: &UpdateManifest,
        capability: InstallCapability,
        handle: &ActiveJobHandle,
    ) -> UpdaterResult<StagedUpdateReport> {
        let job_id = handle.job_id;
        let plan = plan_update(&req.app_dir, manifest, Some(&req.current_version))?;
        let mut metrics = UpdateDeltaMetrics::from_plan(&plan, manifest);
        let total_expected = plan.summary.download_bytes;

        // 持久化下载缓存目录按版本隔离，绝不在开始、暂停或失败时清空
        let downloads_dir = version_downloads_dir(&req.updates_dir, &manifest.version);
        fs::create_dir_all(&downloads_dir)?;

        self.update_job_context(
            job_id,
            Some(&manifest.version),
            Some(0),
            Some(Some(total_expected)),
            None,
            Some(true),
        );
        self.set_phase_if_active(
            job_id,
            CoordinatorPhase::Downloading {
                job_id,
                target_version: manifest.version.clone(),
            },
        );

        let started_at = Instant::now();
        let mut actual_downloaded_bytes: u64 = 0;

        let mut prepared_files: Vec<(String, Vec<u8>, String, bool)> = Vec::new();
        let mut removed_files = Vec::new();
        let mut delta_applied_paths = Vec::new();
        let mut fallback_single_file_paths = Vec::new();
        let mut full_file_downloaded_paths = Vec::new();
        let mut skipped_count: usize = 0;

        let immutable_components: BTreeSet<&str> = manifest
            .components
            .iter()
            .filter(|c| c.immutable)
            .map(|c| c.id.as_str())
            .collect();
        let file_components: BTreeMap<&str, &str> = manifest
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.component.as_str()))
            .collect();

        let mut download_actions: Vec<&PlanAction> = Vec::new();
        for action in &plan.actions {
            match action {
                PlanAction::Skip { path, .. } => {
                    skipped_count += 1;
                    let _is_immutable = file_components
                        .get(path.as_str())
                        .is_some_and(|comp| immutable_components.contains(comp));
                }
                PlanAction::Remove { path } => {
                    removed_files.push(path.clone());
                }
                PlanAction::ApplyDelta { .. } | PlanAction::DownloadFull { .. } => {
                    download_actions.push(action);
                }
            }
        }

        enum DownloadedActionKind {
            Delta,
            FallbackSingleFile,
            FullFile,
        }

        struct DownloadedActionOutcome {
            path: String,
            content: Vec<u8>,
            expected_sha256: String,
            executable: bool,
            downloaded_len: u64,
            kind: DownloadedActionKind,
        }

        let resolved_concurrency = req.concurrency.unwrap_or_default();
        let max_connections = resolved_concurrency.max_connections();
        let (worker_cap, global_budget_limit) = match req.concurrency {
            Some(c) => {
                let configured_workers =
                    effective_concurrent_files(req.max_concurrent_downloads).max(1);
                let cap = c.max_connections();
                (configured_workers.min(cap).max(1), cap)
            }
            None if req.max_concurrent_downloads > 1 => {
                // 显式传入多文件并发数的旧版调用方按其参数执行
                let configured_workers =
                    req.max_concurrent_downloads.clamp(1, MAX_CONCURRENT_FILES);
                (
                    configured_workers,
                    configured_workers
                        .saturating_mul(max_connections)
                        .clamp(1, MAX_DOWNLOAD_CONNECTIONS),
                )
            }
            None => {
                // 未显式指定并发策略时，默认解析为 Adaptive 并与全局并发预算匹配
                let configured_workers =
                    effective_concurrent_files(req.max_concurrent_downloads).max(1);
                (
                    configured_workers.min(max_connections).max(1),
                    max_connections,
                )
            }
        };
        let global_budget = Arc::new(GlobalConcurrencyBudget::new(global_budget_limit));
        if !download_actions.is_empty() {
            let task_count = download_actions.len();
            let worker_count = worker_cap.min(task_count).max(1);
            let per_file_bytes: Vec<AtomicU64> =
                (0..task_count).map(|_| AtomicU64::new(0)).collect();
            let initial_slot_baselines: Vec<Option<u64>> = download_actions
                .iter()
                .map(|action| {
                    let cached = match action {
                        PlanAction::ApplyDelta { path, delta, .. } => cache_artifact_path(
                            &downloads_dir,
                            &delta.patch_sha256,
                            &format!("{path}.pjdelta"),
                        ),
                        PlanAction::DownloadFull { file } => cache_artifact_path(
                            &downloads_dir,
                            &file.archive_sha256,
                            &format!("{}.archive", file.path),
                        ),
                        PlanAction::Skip { .. } | PlanAction::Remove { .. } => return None,
                    };
                    let part_len = existing_part_file_bytes(&cached);
                    (part_len > 0).then_some(part_len)
                })
                .collect();
            let telemetry = Mutex::new(DownloadTelemetry::new(started_at, initial_slot_baselines));
            let next_task = AtomicUsize::new(0);
            let abort_flag = AtomicBool::new(false);
            let slots: Mutex<Vec<Option<UpdaterResult<DownloadedActionOutcome>>>> =
                Mutex::new((0..task_count).map(|_| None).collect());

            let report_slot_progress =
                |slot: usize, item_done: u64, mirror: Option<&str>, detail: String| {
                    per_file_bytes[slot].store(item_done, Ordering::Relaxed);
                    let agg: u64 = per_file_bytes
                        .iter()
                        .map(|b| b.load(Ordering::Relaxed))
                        .sum();
                    let (speed, dominant_mirror, active_sources) = {
                        let mut guard = telemetry
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.record_at(slot, item_done, mirror, Instant::now())
                    };
                    self.update_job_context(
                        job_id,
                        None,
                        Some(agg),
                        Some(Some(total_expected.max(agg))),
                        Some(dominant_mirror.clone()),
                        None,
                    );
                    self.reporter.report(
                        UpdateProgressSnapshot::new(
                            job_id,
                            UpdateProgressPhase::Downloading,
                            agg,
                            Some(total_expected.max(agg)),
                            speed,
                            detail,
                            dominant_mirror,
                        )
                        .with_active_source_count(Some(active_sources))
                        .with_active_threads(Some(global_budget.in_flight().max(1))),
                    );
                };

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    let download_actions_ref = &download_actions;
                    let next_task_ref = &next_task;
                    let abort_flag_ref = &abort_flag;
                    let slots_ref = &slots;
                    let per_file_bytes_ref = &per_file_bytes;
                    let report_ref = &report_slot_progress;
                    let downloads_dir_ref = &downloads_dir;
                    let global_budget_ref = &global_budget;
                    scope.spawn(move || {
                        loop {
                            if abort_flag_ref.load(Ordering::Acquire) {
                                break;
                            }
                            let slot = next_task_ref.fetch_add(1, Ordering::Relaxed);
                            if slot >= task_count {
                                break;
                            }
                            if let Err(ctrl_err) = ensure_not_paused_or_cancelled(handle) {
                                abort_flag_ref.store(true, Ordering::Release);
                                let mut guard = slots_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard[slot] = Some(Err(ctrl_err));
                                break;
                            }

                            let outcome: UpdaterResult<DownloadedActionOutcome> =
                                match download_actions_ref[slot] {
                                    PlanAction::ApplyDelta {
                                        path,
                                        delta,
                                        fallback_full,
                                    } => {
                                        let delta_cache_path = cache_artifact_path(
                                            downloads_dir_ref,
                                            &delta.patch_sha256,
                                            &format!("{path}.pjdelta"),
                                        );
                                        let dl_req = build_resumable_request(
                                            delta_cache_path,
                                            Some(delta.patch_sha256.clone()),
                                            Some(delta.patch_size),
                                            &manifest.version,
                                            handle,
                                            max_connections,
                                            resolved_concurrency,
                                            Some(Arc::clone(global_budget_ref)),
                                        );
                                        let mut chunk_cb = |chunk_done: u64,
                                                            _item_total: Option<u64>,
                                                            mirror: Option<&str>| {
                                            report_ref(
                                                slot,
                                                chunk_done,
                                                mirror,
                                                format!("downloading delta for {path}"),
                                            );
                                        };

                                        let delta_attempt = (|| -> UpdaterResult<(Vec<u8>, u64)> {
                                            let resp = fetcher.download_to_file_resumable(
                                                &delta.patch_url,
                                                &dl_req,
                                                Some(&mut chunk_cb),
                                            )?;
                                            let (patch_bytes, _, _) = read_file_bounded_no_symlink(
                                                &resp.dest_path,
                                                DEFAULT_MAX_OUTPUT_BYTES,
                                            )?;
                                            verify_sha256(
                                                &delta.patch_url,
                                                &patch_bytes,
                                                &delta.patch_sha256,
                                            )?;
                                            let local_path = req.app_dir.join(path);
                                            let (old_bytes, _, _) = read_file_bounded_no_symlink(
                                                &local_path,
                                                DEFAULT_MAX_OUTPUT_BYTES,
                                            )?;
                                            let reconstructed =
                                                apply_delta(&old_bytes, &patch_bytes)?;
                                            verify_sha256(
                                                path,
                                                &reconstructed,
                                                &delta.target_sha256,
                                            )?;
                                            Ok((reconstructed, resp.total_bytes))
                                        })();

                                        match delta_attempt {
                                            Ok((reconstructed, patch_len)) => {
                                                per_file_bytes_ref[slot]
                                                    .store(delta.patch_size, Ordering::Relaxed);
                                                Ok(DownloadedActionOutcome {
                                                    path: path.clone(),
                                                    content: reconstructed,
                                                    expected_sha256: fallback_full.sha256.clone(),
                                                    executable: fallback_full.executable,
                                                    downloaded_len: patch_len,
                                                    kind: DownloadedActionKind::Delta,
                                                })
                                            }
                                            Err(UpdaterError::Cancelled) => {
                                                Err(UpdaterError::Cancelled)
                                            }
                                            Err(UpdaterError::Paused) => Err(UpdaterError::Paused),
                                            Err(err @ UpdaterError::SuspectedHijack { .. }) => {
                                                Err(err)
                                            }
                                            Err(_) => {
                                                // 差分失败自动降级单文件归档下载（仍走持久化缓存与断点续传）
                                                per_file_bytes_ref[slot]
                                                    .store(0, Ordering::Relaxed);
                                                self.download_single_file_archive_with_cb(
                                                    fetcher,
                                                    fallback_full,
                                                    downloads_dir_ref,
                                                    &manifest.version,
                                                    handle,
                                                    max_connections,
                                                    resolved_concurrency,
                                                    Some(Arc::clone(global_budget_ref)),
                                                    &mut |done, mirror| {
                                                        report_ref(
                                                            slot,
                                                            done,
                                                            mirror,
                                                            format!(
                                                                "downloading {}",
                                                                fallback_full.path
                                                            ),
                                                        );
                                                    },
                                                )
                                                .map(|(bytes, dl_len)| {
                                                    per_file_bytes_ref[slot].store(
                                                        fallback_full.archive_size,
                                                        Ordering::Relaxed,
                                                    );
                                                    DownloadedActionOutcome {
                                                        path: path.clone(),
                                                        content: bytes,
                                                        expected_sha256: fallback_full
                                                            .sha256
                                                            .clone(),
                                                        executable: fallback_full.executable,
                                                        downloaded_len: dl_len,
                                                        kind: DownloadedActionKind::FallbackSingleFile,
                                                    }
                                                })
                                            }
                                        }
                                    }
                                    PlanAction::DownloadFull { file } => {
                                        self.download_single_file_archive_with_cb(
                                            fetcher,
                                            file,
                                            downloads_dir_ref,
                                            &manifest.version,
                                            handle,
                                            max_connections,
                                            resolved_concurrency,
                                            Some(Arc::clone(global_budget_ref)),
                                            &mut |done, mirror| {
                                                report_ref(
                                                    slot,
                                                    done,
                                                    mirror,
                                                    format!("downloading {}", file.path),
                                                );
                                            },
                                        )
                                        .map(|(bytes, dl_len)| {
                                            per_file_bytes_ref[slot]
                                                .store(file.archive_size, Ordering::Relaxed);
                                            DownloadedActionOutcome {
                                                path: file.path.clone(),
                                                content: bytes,
                                                expected_sha256: file.sha256.clone(),
                                                executable: file.executable,
                                                downloaded_len: dl_len,
                                                kind: DownloadedActionKind::FullFile,
                                            }
                                        })
                                    }
                                    PlanAction::Skip { .. } | PlanAction::Remove { .. } => {
                                        continue;
                                    }
                                };

                            if outcome.is_err() {
                                abort_flag_ref.store(true, Ordering::Release);
                            }
                            let mut guard = slots_ref
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard[slot] = Some(outcome);
                        }
                    });
                }
            });

            ensure_not_paused_or_cancelled(handle)?;

            let completed_slots = slots
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for slot_result in completed_slots {
                let outcome = match slot_result {
                    Some(res) => res?,
                    None => {
                        return Err(UpdaterError::network(
                            "concurrent download worker terminated before completing all files",
                            None,
                        ));
                    }
                };
                actual_downloaded_bytes =
                    actual_downloaded_bytes.saturating_add(outcome.downloaded_len);
                prepared_files.push((
                    outcome.path.clone(),
                    outcome.content,
                    outcome.expected_sha256,
                    outcome.executable,
                ));
                match outcome.kind {
                    DownloadedActionKind::Delta => delta_applied_paths.push(outcome.path),
                    DownloadedActionKind::FallbackSingleFile => {
                        fallback_single_file_paths.push(outcome.path);
                    }
                    DownloadedActionKind::FullFile => full_file_downloaded_paths.push(outcome.path),
                }
            }
        }

        ensure_not_paused_or_cancelled(handle)?;
        self.set_phase_if_active(
            job_id,
            CoordinatorPhase::Staging {
                job_id,
                target_version: manifest.version.clone(),
            },
        );
        self.reporter.report(UpdateProgressSnapshot::new(
            job_id,
            UpdateProgressPhase::Staging,
            actual_downloaded_bytes,
            Some(actual_downloaded_bytes),
            0,
            "writing staged transaction manifest",
            None,
        ));

        // 仅在全部下载校验完成后重建隔离暂存目录（绝不影响 updates/downloads/<version>/）
        let staging_dir = version_staging_dir(&req.updates_dir, &manifest.version);
        recreate_clean_staging_dir(&staging_dir)?;

        let mut staged_entries = Vec::with_capacity(prepared_files.len());
        for (path, content, expected_sha, executable) in prepared_files {
            let entry =
                write_staged_file(&staging_dir, &path, &content, &expected_sha, executable)?;
            staged_entries.push(entry);
        }

        metrics.download_bytes = actual_downloaded_bytes;
        metrics.saved_bytes = metrics
            .full_package_bytes
            .saturating_sub(actual_downloaded_bytes);
        metrics.savings_ratio = if metrics.full_package_bytes == 0 {
            0.0
        } else {
            (metrics.saved_bytes as f64 / metrics.full_package_bytes as f64).clamp(0.0, 1.0)
        };

        let staged_manifest_path = staging_dir.join(STAGED_MANIFEST_FILE_NAME);
        let staged_manifest = StagedTransactionManifest {
            schema_version: HANDOFF_SCHEMA_VERSION,
            target_version: manifest.version.clone(),
            entries: staged_entries,
            removed_files,
        };
        staged_manifest.write_to_path(&staged_manifest_path)?;

        let handoff = build_and_persist_handoff(
            req,
            &manifest.version,
            &staging_dir,
            &staged_manifest_path,
            capability,
        )?;

        Ok(StagedUpdateReport {
            target_version: manifest.version.clone(),
            delta: metrics,
            delta_applied_paths,
            fallback_single_file_paths,
            full_file_downloaded_paths,
            skipped_count,
            staging_dir,
            handoff,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn download_single_file_archive_with_cb(
        &self,
        fetcher: &dyn ArtifactFetcher,
        file: &unbound_updater_core::ManifestFile,
        downloads_dir: &Path,
        version: &str,
        handle: &ActiveJobHandle,
        max_connections: usize,
        concurrency: ResolvedDownloadConcurrency,
        global_budget: Option<Arc<GlobalConcurrencyBudget>>,
        on_progress: &mut dyn FnMut(u64, Option<&str>),
    ) -> UpdaterResult<(Vec<u8>, u64)> {
        let cache_path = cache_artifact_path(downloads_dir, &file.archive_sha256, &file.path);
        let dl_req = build_resumable_request(
            cache_path,
            Some(file.archive_sha256.clone()),
            Some(file.archive_size),
            version,
            handle,
            max_connections,
            concurrency,
            global_budget,
        );

        let mut chunk_cb = |chunk_done: u64, _item_total: Option<u64>, mirror: Option<&str>| {
            on_progress(chunk_done, mirror);
        };

        let resp =
            fetcher.download_to_file_resumable(&file.archive_url, &dl_req, Some(&mut chunk_cb))?;
        let (raw_bytes, _, _) =
            read_file_bounded_no_symlink(&resp.dest_path, DEFAULT_MAX_OUTPUT_BYTES)?;
        verify_sha256(&file.archive_url, &raw_bytes, &file.archive_sha256)?;

        let decoded = match file.compression.as_str() {
            "none" | "" => raw_bytes,
            "lz" => decompress_bytes(&raw_bytes, DEFAULT_MAX_OUTPUT_BYTES)?,
            other => {
                return Err(UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                    "unsupported single-file archive compression `{other}`"
                ))));
            }
        };
        verify_sha256(&file.path, &decoded, &file.sha256)?;
        Ok((decoded, resp.total_bytes))
    }

    fn stage_from_full_package(
        &self,
        fetcher: &dyn ArtifactFetcher,
        extractor: &dyn ArchiveExtractor,
        req: &IncrementalUpdateRequest,
        fallback: &FullPackageFallback,
        capability: InstallCapability,
        handle: &ActiveJobHandle,
    ) -> UpdaterResult<StagedUpdateReport> {
        let job_id = handle.job_id;
        let downloads_dir = version_downloads_dir(&req.updates_dir, &fallback.target_version);
        fs::create_dir_all(&downloads_dir)?;

        self.update_job_context(
            job_id,
            Some(&fallback.target_version),
            Some(0),
            Some(Some(fallback.size)),
            None,
            Some(true),
        );
        self.set_phase_if_active(
            job_id,
            CoordinatorPhase::Downloading {
                job_id,
                target_version: fallback.target_version.clone(),
            },
        );

        let archive_name = sanitize_full_package_archive_name(&fallback.url);
        let cached_archive_path = downloads_dir.join(archive_name);
        let fallback_concurrency = req.concurrency.unwrap_or_default();
        let fallback_max = fallback_concurrency.max_connections();
        let fallback_budget = Arc::new(GlobalConcurrencyBudget::new(fallback_max));
        let fallback_budget_cb = Arc::clone(&fallback_budget);
        let dl_req = build_resumable_request(
            cached_archive_path.clone(),
            Some(fallback.expected_sha256.clone()),
            Some(fallback.size),
            &fallback.target_version,
            handle,
            fallback_max,
            fallback_concurrency,
            Some(fallback_budget),
        );

        let started_at = Instant::now();
        let initial_part_bytes = existing_part_file_bytes(&cached_archive_path);
        let mut telemetry = DownloadTelemetry::new(
            started_at,
            vec![(initial_part_bytes > 0).then_some(initial_part_bytes)],
        );
        let mut chunk_cb = |done: u64, total: Option<u64>, mirror: Option<&str>| {
            let (speed, dominant_mirror, active_sources) =
                telemetry.record_at(0, done, mirror, Instant::now());
            let eff_total = total.or(Some(fallback.size));
            self.update_job_context(
                job_id,
                None,
                Some(done),
                Some(eff_total),
                Some(dominant_mirror.clone()),
                None,
            );
            self.reporter.report(
                UpdateProgressSnapshot::new(
                    job_id,
                    UpdateProgressPhase::Downloading,
                    done,
                    eff_total,
                    speed,
                    "downloading full fallback package",
                    dominant_mirror,
                )
                .with_active_source_count(Some(active_sources))
                .with_active_threads(Some(fallback_budget_cb.in_flight().max(1))),
            );
        };

        let resp =
            fetcher.download_to_file_resumable(&fallback.url, &dl_req, Some(&mut chunk_cb))?;
        ensure_not_paused_or_cancelled(handle)?;

        self.set_phase_if_active(
            job_id,
            CoordinatorPhase::Verifying {
                job_id,
                target_version: fallback.target_version.clone(),
            },
        );
        // 拒绝符号链接并采用 O(1) 固定内存流式 SHA-256 校验整包，消除大包整文件读入内存的 OOM 风险
        let archive_meta = fs::symlink_metadata(&resp.dest_path)?;
        if archive_meta.file_type().is_symlink() || !archive_meta.file_type().is_file() {
            return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(format!(
                "refusing to verify symlink or non-regular full package `{}`",
                resp.dest_path.display()
            ))));
        }
        ChecksumVerifier::verify_file(&fallback.url, &resp.dest_path, &fallback.expected_sha256)?;

        self.set_phase_if_active(
            job_id,
            CoordinatorPhase::Staging {
                job_id,
                target_version: fallback.target_version.clone(),
            },
        );

        let staging_dir = version_staging_dir(&req.updates_dir, &fallback.target_version);
        recreate_clean_staging_dir(&staging_dir)?;
        let extract_dir = staging_dir.join("extracted");
        fs::create_dir_all(&extract_dir)?;

        extractor.extract(&resp.dest_path, &extract_dir)?;

        // 收集解压后的文件，显式排除 `.portable` 标记并跳过与安装目录字节完全一致的文件
        let mut entries = Vec::new();
        let mut downloaded_paths = Vec::new();
        let mut skipped_count: usize = 0;
        collect_extracted_entries_excluding_portable(
            &extract_dir,
            &extract_dir,
            &req.app_dir,
            &mut entries,
            &mut downloaded_paths,
            &mut skipped_count,
        )?;

        let staged_manifest_path = staging_dir.join(STAGED_MANIFEST_FILE_NAME);
        let staged_manifest = StagedTransactionManifest {
            schema_version: HANDOFF_SCHEMA_VERSION,
            target_version: fallback.target_version.clone(),
            entries,
            removed_files: Vec::new(),
        };
        staged_manifest.write_to_path(&staged_manifest_path)?;

        let handoff = build_and_persist_handoff(
            req,
            &fallback.target_version,
            &staging_dir,
            &staged_manifest_path,
            capability,
        )?;

        let dl_bytes = resp.total_bytes;
        let metrics = UpdateDeltaMetrics {
            download_bytes: dl_bytes,
            full_package_bytes: dl_bytes,
            saved_bytes: 0,
            savings_ratio: 0.0,
            skipped_components: skipped_count as u32,
            is_incremental: false,
        };

        Ok(StagedUpdateReport {
            target_version: fallback.target_version.clone(),
            delta: metrics,
            delta_applied_paths: Vec::new(),
            fallback_single_file_paths: Vec::new(),
            full_file_downloaded_paths: downloaded_paths,
            skipped_count,
            staging_dir,
            handoff,
        })
    }

    /// 校验并暂存本地离线安装包（`.zip` / `.tar.gz` / `.tgz`），原子落盘 `pending-update.json`
    /// 进入 `ReadyToRestart`。
    ///
    /// **安全契约**：
    /// - 严格占用单槽互斥锁，校验路径防穿越、剥离单层顶层目录、排除 `.portable` 并检查预期主程序存在；
    /// - 按三级安全策略（`SignedManifest` / `HashVerified` / `LocalUnverified`）完成校验；
    /// - 绝不提前拉起外部更新器进程，也绝不清空 `updates/downloads/` 持久化下载缓存目录。
    pub fn stage_local_package(
        &self,
        req: &LocalPackageStageRequest,
        on_finalize: Option<FinalizeCallback>,
    ) -> UpdaterResult<LocalPackageStageReport> {
        let capability = detect_install_capability(&req.app_dir);
        if !capability.allows_in_place_update() {
            return Err(UpdaterError::ManagedReadOnlyInstall {
                target_dir: req.app_dir.to_string_lossy().into_owned(),
            });
        }

        let initial_version = req
            .target_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local")
            .to_string();

        let handle = self.try_acquire_slot(
            |job_id| CoordinatorPhase::Verifying {
                job_id,
                target_version: initial_version.clone(),
            },
            on_finalize,
        )?;
        let job_id = handle.job_id;
        self.update_job_context(
            job_id,
            Some(&initial_version),
            None,
            None,
            None,
            Some(false),
        );
        self.reporter.report(UpdateProgressSnapshot::new(
            job_id,
            UpdateProgressPhase::Verifying,
            0,
            None,
            0,
            "inspecting and verifying local update package",
            None,
        ));

        let result = (|| -> UpdaterResult<LocalPackageStageReport> {
            ensure_not_paused_or_cancelled(&handle)?;
            let verified = inspect_and_verify_local_package(req)?;
            ensure_not_paused_or_cancelled(&handle)?;

            self.update_job_context(
                job_id,
                Some(&verified.target_version),
                None,
                None,
                None,
                Some(false),
            );
            self.set_phase_if_active(
                job_id,
                CoordinatorPhase::Staging {
                    job_id,
                    target_version: verified.target_version.clone(),
                },
            );
            self.reporter.report(UpdateProgressSnapshot::new(
                job_id,
                UpdateProgressPhase::Staging,
                0,
                Some(verified.files.len() as u64),
                0,
                "staging verified local update package",
                None,
            ));

            let staging_dir = version_staging_dir(&req.updates_dir, &verified.target_version);
            recreate_clean_staging_dir(&staging_dir)?;

            let mut staged_entries = Vec::with_capacity(verified.files.len());
            let mut staged_paths = Vec::with_capacity(verified.files.len());
            let mut skipped_count: usize = 0;
            for file in &verified.files {
                ensure_not_paused_or_cancelled(&handle)?;
                if is_target_file_identical(
                    &req.app_dir,
                    &file.relative_path,
                    file.bytes.len() as u64,
                    &file.sha256,
                ) {
                    skipped_count += 1;
                    continue;
                }
                let entry = write_staged_file(
                    &staging_dir,
                    &file.relative_path,
                    &file.bytes,
                    &file.sha256,
                    file.executable,
                )?;
                staged_paths.push(file.relative_path.clone());
                staged_entries.push(entry);
            }

            let staged_manifest_path = staging_dir.join(STAGED_MANIFEST_FILE_NAME);
            let staged_manifest = StagedTransactionManifest {
                schema_version: HANDOFF_SCHEMA_VERSION,
                target_version: verified.target_version.clone(),
                entries: staged_entries,
                removed_files: Vec::new(),
            };
            staged_manifest.write_to_path(&staged_manifest_path)?;

            let now = current_unix_secs();
            let handoff = PendingUpdateHandoff {
                schema_version: HANDOFF_SCHEMA_VERSION,
                target_version: verified.target_version.clone(),
                staging_dir: staging_dir.clone(),
                staged_manifest_path,
                target_dir: req.app_dir.clone(),
                relaunch_exe: req.relaunch_exe.clone(),
                updater_binary: req.updater_binary.clone(),
                log_file: req.updates_dir.join(DEFAULT_UPDATER_LOG_FILE_NAME),
                created_at_unix_secs: now,
                expires_at_unix_secs: now.saturating_add(DEFAULT_HANDOFF_TTL_SECS),
                requires_elevation: capability.requires_elevation(),
                skip_installer_version_sync: false,
            };
            let _ = handoff.persist_atomic(&req.updates_dir)?;

            Ok(LocalPackageStageReport {
                target_version: verified.target_version,
                archive_format: verified.archive_format,
                archive_sha256: verified.archive_sha256,
                verification_level: verified.verification_level,
                stripped_top_level_dir: verified.stripped_top_level_dir,
                staged_paths,
                skipped_count,
                staging_dir,
                handoff,
            })
        })();

        match result {
            Ok(report) => {
                let next_phase = CoordinatorPhase::ReadyToRestart {
                    target_version: report.target_version.clone(),
                    requires_elevation: report.handoff.requires_elevation,
                    handoff: Box::new(report.handoff.clone()),
                };
                self.reporter.report(UpdateProgressSnapshot::new(
                    job_id,
                    UpdateProgressPhase::ReadyToRestart,
                    report.staged_paths.len() as u64,
                    Some(report.staged_paths.len() as u64),
                    0,
                    "local package staged and ready to restart",
                    None,
                ));
                self.release_slot(job_id, next_phase, JobTerminalState::Completed);
                Ok(report)
            }
            Err(err) => {
                self.finish_with_error(&handle, &err);
                Err(err)
            }
        }
    }

    /// 显式提交并拉起外部更新器进程（仅当处于 `ReadyToRestart` 时允许调用）。
    pub fn commit_and_restart(
        &self,
        updates_dir: &Path,
        launcher: &dyn ProcessLauncher,
        known_capability: Option<InstallCapability>,
    ) -> UpdaterResult<ExternalUpdaterLaunchPlan> {
        let handoff = self.pending_handoff().ok_or_else(|| {
            UpdaterError::Handoff(String::from(
                "no staged ReadyToRestart update handoff is available",
            ))
        })?;
        commit_and_launch_updater(&handoff, updates_dir, launcher, known_capability)
    }

    /// 宿主退出钩子：若存在有效未过期的 `updates/pending-update.json`，则在退出临界区拉起外部更新器。
    pub fn on_exit(
        &self,
        updates_dir: &Path,
        launcher: &dyn ProcessLauncher,
        known_capability: Option<InstallCapability>,
    ) -> UpdaterResult<Option<ExternalUpdaterLaunchPlan>> {
        run_exit_handoff(updates_dir, launcher, known_capability)
    }

    fn finish_with_error(&self, handle: &ActiveJobHandle, err: &UpdaterError) {
        let job_id = handle.job_id;
        let (ctx, retry_count) = self.snapshot_job_context(job_id);
        match err {
            UpdaterError::Cancelled => {
                self.release_slot(
                    job_id,
                    CoordinatorPhase::Cancelled,
                    JobTerminalState::Cancelled,
                );
                self.reporter.report(UpdateProgressSnapshot::new(
                    job_id,
                    UpdateProgressPhase::Cancelled,
                    0,
                    None,
                    0,
                    "update cancelled",
                    None,
                ));
            }
            UpdaterError::Paused => {
                let phase = CoordinatorPhase::Paused {
                    target_version: ctx.target_version,
                    downloaded_bytes: ctx.downloaded_bytes,
                    total_bytes: ctx.total_bytes,
                    active_mirror_name: ctx.active_mirror_name.clone(),
                };
                self.release_slot(job_id, phase, JobTerminalState::Paused);
                self.reporter.report(UpdateProgressSnapshot::new(
                    job_id,
                    UpdateProgressPhase::Paused,
                    ctx.downloaded_bytes,
                    ctx.total_bytes,
                    0,
                    "update paused",
                    ctx.active_mirror_name,
                ));
            }
            other => {
                let phase = CoordinatorPhase::Failed {
                    summary: other.to_string(),
                    is_network_related: other.is_network_related(),
                    can_resume: ctx.can_resume,
                    retry_count: retry_count.max(handle.retry_count()),
                    active_mirror_name: ctx.active_mirror_name.clone(),
                };
                self.release_slot(job_id, phase, JobTerminalState::Failed);
                self.reporter.report(UpdateProgressSnapshot::new(
                    job_id,
                    UpdateProgressPhase::Failed,
                    ctx.downloaded_bytes,
                    ctx.total_bytes,
                    0,
                    other.to_string(),
                    ctx.active_mirror_name,
                ));
            }
        }
    }
}

fn effective_concurrent_files(configured: usize) -> usize {
    if configured == 0 {
        DEFAULT_MAX_CONCURRENT_FILES
    } else {
        configured.clamp(1, MAX_CONCURRENT_FILES)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper forwards per-request resumable download options without introducing a one-off wrapper struct"
)]
fn build_resumable_request(
    dest_path: PathBuf,
    expected_sha256: Option<String>,
    expected_total_bytes: Option<u64>,
    version: &str,
    handle: &ActiveJobHandle,
    max_connections: usize,
    concurrency: ResolvedDownloadConcurrency,
    global_budget: Option<Arc<GlobalConcurrencyBudget>>,
) -> ResumableDownloadRequest {
    let mut opts = MirrorRequestOptions::public_read_only();
    opts.cancel_flag = Some(Arc::clone(&handle.cancel_flag));
    opts.pause_flag = Some(Arc::clone(&handle.pause_flag));
    opts.retry_counter = Some(Arc::clone(&handle.retry_counter));
    let clamped = max_connections.clamp(1, MAX_DOWNLOAD_CONNECTIONS);
    ResumableDownloadRequest {
        dest_path,
        expected_sha256,
        expected_total_bytes,
        version: Some(version.to_string()),
        options: opts,
        retry_policy: RetryPolicy::default(),
        max_connections: clamped,
        concurrency,
        global_budget,
        min_chunked_bytes: DEFAULT_MIN_CHUNKED_BYTES,
    }
}

fn cache_artifact_path(downloads_dir: &Path, expected_sha256: &str, logical_name: &str) -> PathBuf {
    let prefix: String = expected_sha256
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    let sanitized: String = logical_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let file_name = if prefix.is_empty() {
        sanitized
    } else {
        format!("{prefix}-{sanitized}")
    };
    downloads_dir.join(file_name)
}

struct ResolvedDiscoveryRequest {
    request: IncrementalUpdateRequest,
    expected_manifest_sha256: Option<String>,
    release_notes: Option<String>,
}

fn resolve_request_via_discovery(
    fetcher: &dyn ArtifactFetcher,
    req: &IncrementalUpdateRequest,
    handle: &ActiveJobHandle,
) -> UpdaterResult<Option<ResolvedDiscoveryRequest>> {
    if req.manifest_url_override.is_some() {
        return Ok(Some(ResolvedDiscoveryRequest {
            request: req.clone(),
            expected_manifest_sha256: None,
            release_notes: None,
        }));
    }
    let Some(repo) = req
        .github_repo
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return Ok(Some(ResolvedDiscoveryRequest {
            request: req.clone(),
            expected_manifest_sha256: None,
            release_notes: None,
        }));
    };

    let high_water_store = req
        .discovery_high_water_path
        .clone()
        .map(DiscoveryHighWaterStore::new)
        .unwrap_or_else(|| DiscoveryHighWaterStore::in_updates_dir(&req.updates_dir));

    let mut options = MultiSourceDiscoveryOptions::new(
        repo,
        req.channel,
        &req.target_platform,
        Some(req.current_version.clone()),
    );
    options.channel_index_urls = req.channel_index_urls.clone();
    options.signature_verifier = req.signature_verifier.clone();
    options.high_water_store = Some(Arc::new(high_water_store));
    options.cancel_flag = Some(Arc::clone(&handle.cancel_flag));

    let Some(discovered) = fetcher.discover_release_multi_source(&options)? else {
        return Ok(None);
    };

    let mut resolved = req.clone();
    resolved.asset_base_url = discovered.asset_base_url;
    resolved.manifest_url_override = Some(discovered.manifest_url);
    Ok(Some(ResolvedDiscoveryRequest {
        request: resolved,
        expected_manifest_sha256: discovered.manifest_sha256,
        release_notes: discovered.release_notes,
    }))
}

fn build_up_to_date_summary(req: &IncrementalUpdateRequest) -> UpdateCheckSummary {
    UpdateCheckSummary {
        target_version: req.current_version.clone(),
        published_at: String::new(),
        update_available: false,
        delta: UpdateDeltaMetrics {
            download_bytes: 0,
            full_package_bytes: 0,
            saved_bytes: 0,
            savings_ratio: 0.0,
            skipped_components: 0,
            is_incremental: true,
        },
        install_capability: detect_install_capability(&req.app_dir),
        download_links: UpdateDownloadLinks::default(),
        min_launcher_version: None,
        release_notes: None,
    }
}

fn fetch_and_verify_manifest(
    fetcher: &dyn ArtifactFetcher,
    req: &IncrementalUpdateRequest,
    expected_manifest_sha256: Option<&str>,
    handle: &ActiveJobHandle,
) -> UpdaterResult<UpdateManifest> {
    let url = req.manifest_url();
    let resp = fetcher.fetch_bytes(&url, Some(Arc::clone(&handle.cancel_flag)), None)?;
    ensure_not_paused_or_cancelled(handle)?;
    // 若签名静态通道索引提供了清单 SHA-256，必须在解析前强制校验摘要，不匹配即 Fail-Closed。
    if let Some(expected_sha) = expected_manifest_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        verify_sha256(&url, &resp.bytes, expected_sha)?;
    }
    let raw_json = String::from_utf8(resp.bytes).map_err(|err| {
        UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
            "manifest response is not valid UTF-8: {err}"
        )))
    })?;
    let manifest = UpdateManifest::from_json(&raw_json)?;
    manifest.validate()?;
    if let Some(ref verifier) = req.signature_verifier {
        manifest.verify_signature(verifier.as_ref())?;
    }
    // 防降级校验：目标清单版本严禁低于当前已安装版本（SemVer）
    if let (Ok(target), Ok(current)) = (
        SemVer::parse(&manifest.version),
        SemVer::parse(&req.current_version),
    ) && target < current
    {
        return Err(UpdaterError::CoreUpdate(UpdateError::InvalidVersion(
            format!(
                "manifest version `{}` is a downgrade from current version `{}`",
                manifest.version, req.current_version
            ),
        )));
    }
    Ok(manifest)
}

fn write_staged_file(
    staging_dir: &Path,
    relative_path: &str,
    content: &[u8],
    expected_sha256: &str,
    executable: bool,
) -> UpdaterResult<StagedReplacementEntry> {
    if !is_safe_relative_path(relative_path) {
        return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(
            relative_path.to_string(),
        )));
    }
    let staged_path = staging_dir.join("files").join(relative_path);
    if let Some(parent) = staged_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&staged_path, content)?;
    Ok(StagedReplacementEntry {
        relative_path: relative_path.to_string(),
        staged_path,
        sha256: expected_sha256.to_string(),
        executable,
    })
}

/// 比对 `app_dir` 目标文件大小与 SHA-256；仅当目标文件存在且字节完全一致时返回 `true`。
fn is_target_file_identical(
    app_dir: &Path,
    relative_path: &str,
    expected_len: u64,
    expected_sha256: &str,
) -> bool {
    let target_path = app_dir.join(relative_path);
    let Ok(meta) = fs::metadata(&target_path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected_len {
        return false;
    }
    let Ok(existing_sha) = sha256_file(&target_path) else {
        return false;
    };
    existing_sha.eq_ignore_ascii_case(expected_sha256.trim())
}

fn collect_extracted_entries_excluding_portable(
    root: &Path,
    current: &Path,
    app_dir: &Path,
    out_entries: &mut Vec<StagedReplacementEntry>,
    out_paths: &mut Vec<String>,
    skipped_count: &mut usize,
) -> UpdaterResult<()> {
    let mut read_dir: Vec<_> = fs::read_dir(current)?.collect::<Result<Vec<_>, _>>()?;
    read_dir.sort_by_key(|e| e.file_name());
    for entry in read_dir {
        let path = entry.path();
        // 使用 symlink_metadata 严禁跟随软链，阻断解压产物中的符号链接逃逸
        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() || (!file_type.is_dir() && !file_type.is_file()) {
            let rel_label = path
                .strip_prefix(root)
                .map_or_else(|_| path.display().to_string(), |p| p.display().to_string());
            return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(format!(
                "forbidden symlink or special file in extracted directory: {rel_label}"
            ))));
        }
        if file_type.is_dir() {
            collect_extracted_entries_excluding_portable(
                root,
                &path,
                app_dir,
                out_entries,
                out_paths,
                skipped_count,
            )?;
        } else if file_type.is_file() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name == PORTABLE_MARKER_FILE_NAME)
            {
                // 便携模式兜底解压时显式排除 `.portable` 标记文件
                let _ = fs::remove_file(&path);
                continue;
            }
            let rel = path.strip_prefix(root).map_err(|err| {
                UpdaterError::Handoff(format!("failed to compute relative path: {err}"))
            })?;
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            if !is_safe_relative_path(&rel_posix) {
                return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(rel_posix)));
            }
            let (digest, file_len) = sha256_file_and_len(&path)?;
            if is_target_file_identical(app_dir, &rel_posix, file_len, &digest) {
                // 目标文件字节与 SHA-256 完全一致，直接跳过写入 manifest.entries
                let _ = fs::remove_file(&path);
                *skipped_count += 1;
                continue;
            }
            out_paths.push(rel_posix.clone());
            out_entries.push(StagedReplacementEntry {
                relative_path: rel_posix,
                staged_path: path,
                sha256: digest,
                executable: false,
            });
        }
    }
    Ok(())
}

fn build_and_persist_handoff(
    req: &IncrementalUpdateRequest,
    target_version: &str,
    staging_dir: &Path,
    staged_manifest_path: &Path,
    capability: InstallCapability,
) -> UpdaterResult<PendingUpdateHandoff> {
    let now = current_unix_secs();
    let handoff = PendingUpdateHandoff {
        schema_version: HANDOFF_SCHEMA_VERSION,
        target_version: target_version.to_string(),
        staging_dir: staging_dir.to_path_buf(),
        staged_manifest_path: staged_manifest_path.to_path_buf(),
        target_dir: req.app_dir.clone(),
        relaunch_exe: req.relaunch_exe.clone(),
        updater_binary: req.updater_binary.clone(),
        log_file: req.updates_dir.join(DEFAULT_UPDATER_LOG_FILE_NAME),
        created_at_unix_secs: now,
        expires_at_unix_secs: now.saturating_add(DEFAULT_HANDOFF_TTL_SECS),
        requires_elevation: capability.requires_elevation(),
        skip_installer_version_sync: false,
    };
    let _ = handoff.persist_atomic(&req.updates_dir)?;
    Ok(handoff)
}

fn ensure_not_paused_or_cancelled(handle: &ActiveJobHandle) -> UpdaterResult<()> {
    if handle.is_cancelled() {
        return Err(UpdaterError::Cancelled);
    }
    if handle.is_paused() {
        return Err(UpdaterError::Paused);
    }
    Ok(())
}

fn existing_part_file_bytes(dest_path: &Path) -> u64 {
    fs::metadata(part_file_path(dest_path)).map_or(0, |meta| meta.len())
}

/// 下载会话遥测聚合器（按槽位追踪断点续传基线、会话增量速率与主导源防抖）。
struct DownloadTelemetry {
    slot_baselines: Vec<Option<u64>>,
    slot_prev_bytes: Vec<u64>,
    session_new_bytes: u64,
    speed_tracker: SessionSpeedTracker,
    source_tracker: DominantSourceTracker,
}

impl DownloadTelemetry {
    fn new(started_at: Instant, initial_slot_baselines: Vec<Option<u64>>) -> Self {
        let slot_prev_bytes = initial_slot_baselines
            .iter()
            .map(|b| b.unwrap_or(0))
            .collect();
        Self {
            slot_baselines: initial_slot_baselines,
            slot_prev_bytes,
            session_new_bytes: 0,
            // 速率基线固定为 0，因为我们仅把各槽位相对于自身起始基线的新增字节累加到 session_new_bytes
            speed_tracker: SessionSpeedTracker::with_baseline(started_at, 0),
            source_tracker: DominantSourceTracker::new(),
        }
    }

    fn record_at(
        &mut self,
        slot: usize,
        item_done: u64,
        mirror: Option<&str>,
        now: Instant,
    ) -> (u64, Option<String>, usize) {
        let delta_for_slot = if let (Some(baseline), Some(prev)) = (
            self.slot_baselines.get_mut(slot),
            self.slot_prev_bytes.get_mut(slot),
        ) {
            if baseline.is_none() {
                // 该槽位首次回调且磁盘无 .part 基线：锁定首帧存量，避免无侧文件测试桩把历史字节算入速率
                *baseline = Some(item_done);
                *prev = item_done;
                0
            } else if item_done < *prev {
                // 差分降级单文件归档等导致槽位字节回退时重置该槽位基线，不计入负向或虚高增量
                *baseline = Some(item_done);
                *prev = item_done;
                0
            } else {
                let delta = item_done.saturating_sub(*prev);
                *prev = item_done;
                delta
            }
        } else {
            0
        };

        self.session_new_bytes = self.session_new_bytes.saturating_add(delta_for_slot);
        let speed = self.speed_tracker.record_at(self.session_new_bytes, now);
        let (dominant_mirror, active_sources) =
            self.source_tracker.record_at(mirror, delta_for_slot, now);
        (speed, dominant_mirror, active_sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::transport::DEFAULT_DOWNLOAD_CONNECTIONS;
    use unbound_updater_core::{
        ComponentSpec, DELTA_ALGORITHM_V1, DeltaPatch, FullPackage, MANIFEST_SCHEMA_VERSION,
        ManifestFile, MemoryArchiveExtractor, compress_bytes, generate_delta,
    };

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "unbound-updater-engine-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct MemoryFetcher {
        files: BTreeMap<String, Vec<u8>>,
    }

    impl MemoryFetcher {
        fn new() -> Self {
            Self {
                files: BTreeMap::new(),
            }
        }

        fn insert(mut self, url: impl Into<String>, bytes: Vec<u8>) -> Self {
            self.files.insert(url.into(), bytes);
            self
        }
    }

    impl ArtifactFetcher for MemoryFetcher {
        fn fetch_bytes(
            &self,
            url: &str,
            cancel_flag: Option<Arc<AtomicBool>>,
            mut on_chunk: Option<DownloadChunkCallback<'_>>,
        ) -> UpdaterResult<HttpDownloadResponse> {
            if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return Err(UpdaterError::Cancelled);
            }
            let Some(bytes) = self.files.get(url) else {
                return Err(UpdaterError::network(
                    format!("missing mock artifact `{url}`"),
                    Some(404),
                ));
            };
            if let Some(cb) = on_chunk.as_mut() {
                cb(bytes.len() as u64, Some(bytes.len() as u64), None);
            }
            Ok(HttpDownloadResponse {
                bytes: bytes.clone(),
                status_code: 200,
                final_url: url.to_string(),
                active_mirror_name: None,
                etag: None,
            })
        }
    }

    struct CountingLauncher {
        count: Arc<AtomicU64>,
    }

    impl ProcessLauncher for CountingLauncher {
        fn launch(&self, _plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>> {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(Some(9999))
        }
    }

    /// 可控暂停/失败测试桩：首次下载写入半截 `.part` 后触发暂停或失败，第二次从 `.part` 续传完成。
    struct ScriptedResumableFetcher {
        payload: Vec<u8>,
        mode: AtomicU32, // 0 = pause halfway, 1 = fail after retries, 2 = resume & complete
        mirror_name: String,
    }

    impl ArtifactFetcher for ScriptedResumableFetcher {
        fn fetch_bytes(
            &self,
            _url: &str,
            _cancel_flag: Option<Arc<AtomicBool>>,
            _on_chunk: Option<DownloadChunkCallback<'_>>,
        ) -> UpdaterResult<HttpDownloadResponse> {
            Err(UpdaterError::network("manifest unavailable", Some(404)))
        }

        fn download_to_file_resumable(
            &self,
            url: &str,
            req: &ResumableDownloadRequest,
            mut on_chunk: Option<DownloadChunkCallback<'_>>,
        ) -> UpdaterResult<FileDownloadResponse> {
            let part = part_file_path(&req.dest_path);
            let half = self.payload.len() / 2;
            match self.mode.load(Ordering::SeqCst) {
                0 => {
                    fs::write(&part, &self.payload[..half])?;
                    if let Some(cb) = on_chunk.as_mut() {
                        cb(
                            half as u64,
                            Some(self.payload.len() as u64),
                            Some(&self.mirror_name),
                        );
                    }
                    if let Some(ref pause_flag) = req.options.pause_flag {
                        pause_flag.store(true, Ordering::SeqCst);
                    }
                    Err(UpdaterError::Paused)
                }
                1 => {
                    fs::write(&part, &self.payload[..half])?;
                    if let Some(cb) = on_chunk.as_mut() {
                        cb(
                            half as u64,
                            Some(self.payload.len() as u64),
                            Some(&self.mirror_name),
                        );
                    }
                    if let Some(ref counter) = req.options.retry_counter {
                        counter.fetch_add(2, Ordering::Relaxed);
                    }
                    Err(UpdaterError::network("simulated upstream 503", Some(503)))
                }
                _ => {
                    // 验证此前写入的 `.part` 仍完整保留在持久化下载缓存目录中
                    let existing = fs::read(&part)?;
                    assert_eq!(existing, self.payload[..half]);
                    fs::write(&req.dest_path, &self.payload)?;
                    let _ = fs::remove_file(&part);
                    if let Some(cb) = on_chunk.as_mut() {
                        cb(
                            self.payload.len() as u64,
                            Some(self.payload.len() as u64),
                            Some(&self.mirror_name),
                        );
                    }
                    Ok(FileDownloadResponse {
                        dest_path: req.dest_path.clone(),
                        total_bytes: self.payload.len() as u64,
                        sha256: sha256_hex(&self.payload),
                        status_code: 206,
                        final_url: url.to_string(),
                        active_mirror_name: Some(self.mirror_name.clone()),
                        resumed_from_part: true,
                        retry_count: 0,
                    })
                }
            }
        }
    }

    #[test]
    fn single_slot_mutex_rejects_reentrancy_and_cancel_finalizes_old_job() {
        let coordinator = UpdateCoordinator::default();
        let finalized = Arc::new(Mutex::new(Vec::<(u64, JobTerminalState)>::new()));
        let fin_clone = Arc::clone(&finalized);

        let handle = coordinator
            .try_acquire_slot(
                |job_id| CoordinatorPhase::Checking { job_id },
                Some(Box::new(move |id, state| {
                    fin_clone.lock().unwrap().push((id, state));
                })),
            )
            .unwrap();
        assert!(coordinator.is_busy());

        // 运行中重复占位必须返回 AlreadyInProgress
        let dup =
            coordinator.try_acquire_slot(|job_id| CoordinatorPhase::Checking { job_id }, None);
        assert!(matches!(
            dup,
            Err(UpdaterError::AlreadyInProgress { active_job_id }) if active_job_id == handle.job_id
        ));

        // 取消时必须先终结旧 TaskId 并释放槽位
        let cancelled = coordinator.cancel_active();
        assert_eq!(cancelled, Some(handle.job_id));
        assert!(handle.is_cancelled());
        assert!(!coordinator.is_busy());
        assert_eq!(coordinator.phase(), CoordinatorPhase::Cancelled);
        assert_eq!(
            *finalized.lock().unwrap(),
            vec![(handle.job_id, JobTerminalState::Cancelled)]
        );

        // 释放后可再次获取新槽位
        let next = coordinator
            .try_acquire_slot(|job_id| CoordinatorPhase::Checking { job_id }, None)
            .unwrap();
        assert_ne!(next.job_id, handle.job_id);
        let _ = coordinator.cancel_active();
    }

    #[test]
    fn pause_during_download_preserves_cache_and_resumes_to_ready_to_restart_without_spawning() {
        let root = unique_dir("pause-resume");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();

        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let pkg_bytes = b"0123456789abcdefghij".to_vec();
        let fetcher = ScriptedResumableFetcher {
            payload: pkg_bytes.clone(),
            mode: AtomicU32::new(0),
            mirror_name: String::from("Mirror Alpha"),
        };
        let extractor = MemoryArchiveExtractor::new().with_file("app.bin", b"v2-bin".to_vec());
        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from("https://releases.example.org/v2.0.0"),
            manifest_url_override: None,
            current_version: String::from("1.0.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            signature_verifier: None,
            full_package_fallback: Some(FullPackageFallback {
                target_version: String::from("2.0.0"),
                url: String::from("https://releases.example.org/v2.0.0/app-2.0.0.tar.gz"),
                expected_sha256: sha256_hex(&pkg_bytes),
                size: pkg_bytes.len() as u64,
            }),
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let finalized = Arc::new(Mutex::new(Vec::<(u64, JobTerminalState)>::new()));
        let fin_clone = Arc::clone(&finalized);
        let coordinator = UpdateCoordinator::default();

        // 1. 首次下载中途暂停
        let err = coordinator
            .stage_incremental_update_with_extractor(
                &fetcher,
                &extractor,
                &req,
                Some(Box::new(move |id, state| {
                    fin_clone.lock().unwrap().push((id, state));
                })),
            )
            .unwrap_err();
        assert!(matches!(err, UpdaterError::Paused));
        assert!(!coordinator.is_busy());
        assert_eq!(
            coordinator.phase(),
            CoordinatorPhase::Paused {
                target_version: String::from("2.0.0"),
                downloaded_bytes: 10,
                total_bytes: Some(20),
                active_mirror_name: Some(String::from("Mirror Alpha")),
            }
        );
        assert_eq!(finalized.lock().unwrap()[0].1, JobTerminalState::Paused);
        // 暂停绝不清空版本下载缓存目录，且不提前生成 pending-update.json
        let part_in_cache =
            part_file_path(&version_downloads_dir(&updates_dir, "2.0.0").join("app-2.0.0.tar.gz"));
        assert!(part_in_cache.is_file());
        assert!(!PendingUpdateHandoff::file_path(&updates_dir).exists());

        // 2. 恢复继续下载至 ReadyToRestart
        fetcher.mode.store(2, Ordering::SeqCst);
        let report = coordinator
            .stage_incremental_update_with_extractor(&fetcher, &extractor, &req, None)
            .unwrap();
        assert_eq!(report.target_version, "2.0.0");
        assert!(matches!(
            coordinator.phase(),
            CoordinatorPhase::ReadyToRestart { .. }
        ));
        assert!(PendingUpdateHandoff::file_path(&updates_dir).is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_download_retains_resumable_context_retry_count_mirror_and_cache() {
        let root = unique_dir("failed-resumable");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();

        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let pkg_bytes = b"0123456789abcdefghij".to_vec();
        let fetcher = ScriptedResumableFetcher {
            payload: pkg_bytes.clone(),
            mode: AtomicU32::new(1),
            mirror_name: String::from("Mirror Beta"),
        };
        let extractor = MemoryArchiveExtractor::new().with_file("app.bin", b"v2-bin".to_vec());
        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from("https://releases.example.org/v2.0.0"),
            manifest_url_override: None,
            current_version: String::from("1.0.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            signature_verifier: None,
            full_package_fallback: Some(FullPackageFallback {
                target_version: String::from("2.0.0"),
                url: String::from("https://releases.example.org/v2.0.0/app-2.0.0.tar.gz"),
                expected_sha256: sha256_hex(&pkg_bytes),
                size: pkg_bytes.len() as u64,
            }),
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let coordinator = UpdateCoordinator::default();
        let err = coordinator
            .stage_incremental_update_with_extractor(&fetcher, &extractor, &req, None)
            .unwrap_err();
        assert!(err.is_network_related());
        assert!(!coordinator.is_busy());

        match coordinator.phase() {
            CoordinatorPhase::Failed {
                is_network_related,
                can_resume,
                retry_count,
                active_mirror_name,
                ..
            } => {
                assert!(is_network_related);
                assert!(can_resume);
                assert_eq!(retry_count, 2);
                assert_eq!(active_mirror_name.as_deref(), Some("Mirror Beta"));
            }
            other => panic!("expected Failed phase with resumable context, got {other:?}"),
        }

        // 失败同样绝不清空版本下载缓存目录，可直接从断点重试完成
        let part_in_cache =
            part_file_path(&version_downloads_dir(&updates_dir, "2.0.0").join("app-2.0.0.tar.gz"));
        assert!(part_in_cache.is_file());

        fetcher.mode.store(2, Ordering::SeqCst);
        let report = coordinator
            .stage_incremental_update_with_extractor(&fetcher, &extractor, &req, None)
            .unwrap();
        assert_eq!(report.target_version, "2.0.0");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn incremental_pipeline_skips_immutable_applies_delta_and_stages_ready_to_restart_without_spawning()
     {
        let root = unique_dir("incremental");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(app_dir.join("runtime")).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();

        // 1. 不可变组件（哈希一致，应 100% Skip）
        let immutable_bytes = vec![0xAA; 4096];
        fs::write(app_dir.join("runtime/core.dll"), &immutable_bytes).unwrap();

        // 2. 变更主程序（应命中 ApplyDelta）
        let old_exe: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        let mut new_exe = old_exe.clone();
        new_exe[4000..4016].fill(0x5A);
        fs::write(app_dir.join("app.exe"), &old_exe).unwrap();
        let patch_bytes = generate_delta(&old_exe, &new_exe).unwrap();
        let exe_lz = compress_bytes(&new_exe);

        // 3. 损坏差分补丁文件（应自动降级至单文件 .pjlz 归档）
        let old_cfg = b"version=1\nmode=old\n".to_vec();
        let new_cfg = b"version=2\nmode=new\n".to_vec();
        fs::write(app_dir.join("config.bin"), &old_cfg).unwrap();
        let cfg_lz = compress_bytes(&new_cfg);

        let updater_bin = root.join("pengj-updater.exe");
        fs::write(&updater_bin, b"updater-binary").unwrap();

        let base = "https://releases.example.org/v2.0.0";
        let manifest = UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("2.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x64"),
            published_at: String::from("2026-12-08T00:00:00Z"),
            full_package: Some(FullPackage {
                url: format!("{base}/app-2.0.0.tar.gz"),
                sha256: sha256_hex(b"full-placeholder"),
                size: 50_000,
                compression: String::from("tar.gz"),
            }),
            components: vec![
                ComponentSpec {
                    id: String::from("runtime"),
                    immutable: true,
                },
                ComponentSpec {
                    id: String::from("app"),
                    immutable: false,
                },
            ],
            files: vec![
                ManifestFile {
                    path: String::from("runtime/core.dll"),
                    sha256: sha256_hex(&immutable_bytes),
                    size: immutable_bytes.len() as u64,
                    executable: false,
                    component: String::from("runtime"),
                    archive_url: format!("{base}/runtime-core.dll"),
                    archive_sha256: sha256_hex(&immutable_bytes),
                    archive_size: immutable_bytes.len() as u64,
                    compression: String::from("none"),
                },
                ManifestFile {
                    path: String::from("app.exe"),
                    sha256: sha256_hex(&new_exe),
                    size: new_exe.len() as u64,
                    executable: true,
                    component: String::from("app"),
                    archive_url: format!("{base}/app.exe.pjlz"),
                    archive_sha256: sha256_hex(&exe_lz),
                    archive_size: exe_lz.len() as u64,
                    compression: String::from("lz"),
                },
                ManifestFile {
                    path: String::from("config.bin"),
                    sha256: sha256_hex(&new_cfg),
                    size: new_cfg.len() as u64,
                    executable: false,
                    component: String::from("app"),
                    archive_url: format!("{base}/config.bin.pjlz"),
                    archive_sha256: sha256_hex(&cfg_lz),
                    archive_size: cfg_lz.len() as u64,
                    compression: String::from("lz"),
                },
            ],
            deltas: vec![
                DeltaPatch {
                    target_path: String::from("app.exe"),
                    from_version: String::from("1.0.0"),
                    from_sha256: sha256_hex(&old_exe),
                    target_sha256: sha256_hex(&new_exe),
                    algorithm: String::from(DELTA_ALGORITHM_V1),
                    patch_url: format!("{base}/app.exe.pjdelta"),
                    patch_sha256: sha256_hex(&patch_bytes),
                    patch_size: patch_bytes.len() as u64,
                },
                DeltaPatch {
                    target_path: String::from("config.bin"),
                    from_version: String::from("1.0.0"),
                    from_sha256: sha256_hex(&old_cfg),
                    target_sha256: sha256_hex(&new_cfg),
                    algorithm: String::from(DELTA_ALGORITHM_V1),
                    patch_url: format!("{base}/config.bin.pjdelta"),
                    patch_sha256: sha256_hex(b"expected-good-patch"),
                    patch_size: 16,
                },
            ],
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        };

        let fetcher = MemoryFetcher::new()
            .insert(
                format!("{base}/update-manifest-linux-x64.json"),
                manifest.to_json_pretty().into_bytes(),
            )
            .insert(format!("{base}/app.exe.pjdelta"), patch_bytes)
            .insert(
                format!("{base}/config.bin.pjdelta"),
                b"corrupted-patch".to_vec(),
            )
            .insert(format!("{base}/config.bin.pjlz"), cfg_lz);

        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from(base),
            manifest_url_override: None,
            current_version: String::from("1.0.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.exe"),
            signature_verifier: None,
            full_package_fallback: None,
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let coordinator = UpdateCoordinator::default();
        let report = coordinator
            .stage_incremental_update(&fetcher, &req, None)
            .unwrap();

        assert_eq!(report.skipped_count, 1);
        assert_eq!(report.delta_applied_paths, vec!["app.exe"]);
        assert_eq!(report.fallback_single_file_paths, vec!["config.bin"]);
        assert!(report.delta.is_incremental);
        assert!(report.delta.saved_bytes > 0);
        // 绝不原地覆盖运行中的 app.exe
        assert_eq!(fs::read(app_dir.join("app.exe")).unwrap(), old_exe);
        // 隔离暂存中已还原最新字节
        assert_eq!(
            fs::read(report.staging_dir.join("files/app.exe")).unwrap(),
            new_exe
        );
        // 持久化下载缓存目录已按版本独立落盘
        assert!(version_downloads_dir(&updates_dir, "2.0.0").is_dir());
        // 状态转入 ReadyToRestart 且尚未拉起任何外部更新器
        assert!(matches!(
            coordinator.phase(),
            CoordinatorPhase::ReadyToRestart { .. }
        ));
        assert!(PendingUpdateHandoff::file_path(&updates_dir).is_file());

        // 显式 commit_and_restart 才拉起外部更新器
        let launch_count = Arc::new(AtomicU64::new(0));
        let launcher = CountingLauncher {
            count: Arc::clone(&launch_count),
        };
        assert_eq!(launch_count.load(Ordering::SeqCst), 0);
        let _plan = coordinator
            .commit_and_restart(
                &updates_dir,
                &launcher,
                Some(InstallCapability::WritableUserOrPortable),
            )
            .unwrap();
        assert_eq!(launch_count.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn full_package_fallback_excludes_portable_marker() {
        let root = unique_dir("full-fallback");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();

        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let pkg_bytes = b"mock-archive-content".to_vec();
        let pkg_url = "https://releases.example.org/v2.0.0/app-full.tar.gz";

        let fetcher = MemoryFetcher::new().insert(pkg_url, pkg_bytes.clone());
        let extractor = MemoryArchiveExtractor::new()
            .with_file("app.bin", b"new-binary".to_vec())
            .with_file(PORTABLE_MARKER_FILE_NAME, b"marker".to_vec());

        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from("https://releases.example.org/v2.0.0"),
            manifest_url_override: None,
            current_version: String::from("1.0.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            signature_verifier: None,
            full_package_fallback: Some(FullPackageFallback {
                target_version: String::from("2.0.0"),
                url: String::from(pkg_url),
                expected_sha256: sha256_hex(&pkg_bytes),
                size: pkg_bytes.len() as u64,
            }),
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let coordinator = UpdateCoordinator::default();
        let report = coordinator
            .stage_incremental_update_with_extractor(&fetcher, &extractor, &req, None)
            .unwrap();

        assert!(!report.delta.is_incremental);
        assert_eq!(report.full_file_downloaded_paths, vec!["app.bin"]);
        assert!(
            !report
                .staging_dir
                .join("extracted")
                .join(PORTABLE_MARKER_FILE_NAME)
                .exists()
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let offset = out.len() as u32;
            let crc = crc32_test(data);
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // store
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        // EOCD
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn crc32_test(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
            }
        }
        !crc
    }

    fn build_test_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut tar = Vec::new();
        for (name, data) in entries {
            let mut header = [0u8; 512];
            let nb = name.as_bytes();
            header[..nb.len()].copy_from_slice(nb);
            header[100..108].copy_from_slice(b"0000755\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            let size_octal = format!("{:011o}\0", data.len());
            header[124..136].copy_from_slice(size_octal.as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].fill(b' ');
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            let cksum_str = format!("{cksum:06o}\0 ");
            header[148..156].copy_from_slice(cksum_str.as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar.resize(tar.len() + (512 - rem), 0);
            }
        }
        tar.resize(tar.len() + 1024, 0);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    struct StaticSignatureVerifier {
        expected_sig: String,
    }

    impl ManifestSignatureVerifier for StaticSignatureVerifier {
        fn verify(&self, _payload: &[u8], signature_hex: &str) -> Result<(), UpdateError> {
            if signature_hex == self.expected_sig {
                Ok(())
            } else {
                Err(UpdateError::Signature(String::from("signature mismatch")))
            }
        }
    }

    #[test]
    fn download_links_derive_mirror_direct_and_release_page_with_health_demotion() {
        let direct =
            "https://github.com/example-org/sample-app/releases/download/v2.1.0/sample-app.zip";
        let mut profile = SharedNetworkProfile::default();
        assert!(!profile.mirror_rules.is_empty());

        // 启用内置镜像时应推导出首个健康镜像直链、原站直链与 Release 页面
        let links = UpdateDownloadLinks::from_direct_url(Some(direct), Some(&profile), None, None);
        assert!(links.has_any());
        assert_eq!(links.direct_url.as_deref(), Some(direct));
        assert_eq!(
            links.release_page_url.as_deref(),
            Some("https://github.com/example-org/sample-app/releases/tag/v2.1.0")
        );
        let first_mirror = links.mirror_url.clone().expect("mirror_url should exist");
        assert!(first_mirror.ends_with(direct));

        // 若首个内置镜像在会话内连续失败被降权，应自动切换至下一条健康镜像
        let mut tracker = MirrorHealthTracker::default();
        let first_id = profile.mirror_rules[0].id.clone();
        tracker.record_failure(&first_id);
        tracker.record_failure(&first_id);
        let demoted_links = UpdateDownloadLinks::from_direct_url(
            Some(direct),
            Some(&profile),
            Some(&tracker),
            None,
        );
        assert_ne!(demoted_links.mirror_url, links.mirror_url);
        assert!(demoted_links.mirror_url.is_some());

        // 关闭全部镜像规则后 mirror_url 必须为 None，仅保留直链与 Release 页
        for rule in &mut profile.mirror_rules {
            rule.enabled = false;
        }
        let disabled_links =
            UpdateDownloadLinks::from_direct_url(Some(direct), Some(&profile), None, None);
        assert!(disabled_links.mirror_url.is_none());
        assert_eq!(disabled_links.direct_url.as_deref(), Some(direct));
        assert_eq!(
            disabled_links.release_page_url.as_deref(),
            Some("https://github.com/example-org/sample-app/releases/tag/v2.1.0")
        );
    }

    #[test]
    fn stage_local_package_zip_and_tar_gz_strip_wrapper_exclude_portable_and_stage_unverified() {
        use crate::local_package::{LocalPackageArchiveFormat, LocalPackageVerificationLevel};

        let root = unique_dir("local-pkg-unverified");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();
        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        // 1. `.zip` 带单层顶层包装目录与 `.portable` 标记
        let zip_path = root.join("release-v2.2.0.zip");
        let zip_bytes = build_test_zip(&[
            ("sample-v2.2.0/app.bin", b"new-zip-binary"),
            ("sample-v2.2.0/assets/theme.json", br#"{"dark":true}"#),
            ("sample-v2.2.0/.portable", b"portable-flag"),
        ]);
        fs::write(&zip_path, &zip_bytes).unwrap();

        let coordinator = UpdateCoordinator::default();
        let req = LocalPackageStageRequest {
            archive_path: zip_path,
            expected_executable_name: String::from("app.bin"),
            target_version: Some(String::from("2.2.0")),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin.clone(),
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: None,
        };
        let report = coordinator.stage_local_package(&req, None).unwrap();
        assert_eq!(report.archive_format, LocalPackageArchiveFormat::Zip);
        assert_eq!(
            report.verification_level,
            LocalPackageVerificationLevel::LocalUnverified
        );
        assert_eq!(
            report.stripped_top_level_dir.as_deref(),
            Some("sample-v2.2.0")
        );
        assert!(report.staged_paths.contains(&String::from("app.bin")));
        assert!(
            report
                .staged_paths
                .contains(&String::from("assets/theme.json"))
        );
        assert!(
            !report
                .staged_paths
                .iter()
                .any(|p| p.ends_with(PORTABLE_MARKER_FILE_NAME))
        );
        assert!(matches!(
            coordinator.phase(),
            CoordinatorPhase::ReadyToRestart { .. }
        ));
        assert!(PendingUpdateHandoff::file_path(&updates_dir).is_file());

        // 2. `.tar.gz` 离线导入 + 参考 SHA-256 命中 HashVerified
        let tgz_path = root.join("release-v2.3.0.tar.gz");
        let tgz_bytes = build_test_tar_gz(&[
            ("pkg-v2.3.0/app.bin", b"new-tgz-binary"),
            ("pkg-v2.3.0/.portable", b"ignored"),
        ]);
        let tgz_sha = sha256_hex(&tgz_bytes);
        fs::write(&tgz_path, &tgz_bytes).unwrap();

        let req_tgz = LocalPackageStageRequest {
            archive_path: tgz_path,
            expected_executable_name: String::from("app.bin"),
            target_version: Some(String::from("2.3.0")),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: Some(tgz_sha),
            signature_verifier: None,
        };
        let report_tgz = coordinator.stage_local_package(&req_tgz, None).unwrap();
        assert_eq!(report_tgz.archive_format, LocalPackageArchiveFormat::TarGz);
        assert_eq!(
            report_tgz.verification_level,
            LocalPackageVerificationLevel::HashVerified
        );
        assert_eq!(report_tgz.staged_paths, vec!["app.bin"]);
        assert_eq!(
            fs::read(report_tgz.staging_dir.join("files/app.bin")).unwrap(),
            b"new-tgz-binary"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_local_package_rejects_zip_slip_hash_mismatch_and_missing_executable() {
        let root = unique_dir("local-pkg-guards");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();
        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let coordinator = UpdateCoordinator::default();

        // 1. 路径穿越 zip-slip 必须被拦截且不落盘任何文件
        let evil_zip = root.join("evil.zip");
        fs::write(
            &evil_zip,
            build_test_zip(&[("../escape.txt", b"boom"), ("app.bin", b"ok")]),
        )
        .unwrap();
        let req_evil = LocalPackageStageRequest {
            archive_path: evil_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: Some(String::from("2.4.0")),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin.clone(),
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: None,
        };
        let err = coordinator
            .stage_local_package(&req_evil, None)
            .unwrap_err();
        assert!(matches!(
            err,
            UpdaterError::CoreUpdate(UpdateError::UnsafePath(_))
        ));
        assert!(!PendingUpdateHandoff::file_path(&updates_dir).exists());

        // 2. 缺少预期主程序必须拒绝
        let missing_exe_zip = root.join("missing-exe.zip");
        fs::write(
            &missing_exe_zip,
            build_test_zip(&[("readme.txt", b"hello")]),
        )
        .unwrap();
        let req_missing = LocalPackageStageRequest {
            archive_path: missing_exe_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: Some(String::from("2.4.0")),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin.clone(),
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: None,
        };
        assert!(matches!(
            coordinator.stage_local_package(&req_missing, None),
            Err(UpdaterError::InvalidConfig(_))
        ));

        // 3. 提供了 expected_sha256 但不匹配必须拒绝
        let ok_zip = root.join("ok.zip");
        fs::write(&ok_zip, build_test_zip(&[("app.bin", b"good")])).unwrap();
        let req_bad_hash = LocalPackageStageRequest {
            archive_path: ok_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: Some(String::from("2.4.0")),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: Some("0".repeat(64)),
            signature_verifier: None,
        };
        assert!(matches!(
            coordinator.stage_local_package(&req_bad_hash, None),
            Err(UpdaterError::CoreUpdate(
                UpdateError::ChecksumMismatch { .. }
            ))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_local_package_enforces_signed_manifest_tier_when_present() {
        use crate::local_package::LocalPackageVerificationLevel;

        let root = unique_dir("local-pkg-signed");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();
        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let bin_bytes = b"signed-app-binary-v3".to_vec();
        let manifest = UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("3.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x64"),
            published_at: String::from("2026-12-10T00:00:00Z"),
            full_package: None,
            components: vec![ComponentSpec {
                id: String::from("app"),
                immutable: false,
            }],
            files: vec![ManifestFile {
                path: String::from("app.bin"),
                sha256: sha256_hex(&bin_bytes),
                size: bin_bytes.len() as u64,
                executable: true,
                component: String::from("app"),
                archive_url: String::from("https://releases.example.org/v3.0.0/app.bin"),
                archive_sha256: sha256_hex(&bin_bytes),
                archive_size: bin_bytes.len() as u64,
                compression: String::from("none"),
            }],
            deltas: Vec::new(),
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: Some("a".repeat(128)),
        };
        let manifest_bytes = manifest.to_json_pretty().into_bytes();

        let signed_zip = root.join("signed-v3.zip");
        fs::write(
            &signed_zip,
            build_test_zip(&[("manifest.json", &manifest_bytes), ("app.bin", &bin_bytes)]),
        )
        .unwrap();

        let coordinator = UpdateCoordinator::default();
        let good_verifier = Arc::new(StaticSignatureVerifier {
            expected_sig: "a".repeat(128),
        });
        let req = LocalPackageStageRequest {
            archive_path: signed_zip.clone(),
            expected_executable_name: String::from("app.bin"),
            target_version: None,
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin.clone(),
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: Some(good_verifier),
        };
        let report = coordinator.stage_local_package(&req, None).unwrap();
        assert_eq!(report.target_version, "3.0.0");
        assert_eq!(
            report.verification_level,
            LocalPackageVerificationLevel::SignedManifest
        );

        // 验签失败必须直接拒绝
        let bad_verifier = Arc::new(StaticSignatureVerifier {
            expected_sig: "b".repeat(128),
        });
        let req_bad_sig = LocalPackageStageRequest {
            archive_path: signed_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: None,
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: Some(bad_verifier),
        };
        assert!(matches!(
            coordinator.stage_local_package(&req_bad_sig, None),
            Err(UpdaterError::CoreUpdate(UpdateError::Signature(_)))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ed25519_verifier_end_to_end_covers_degrade_zero_key_valid_and_tampered() {
        use ed25519_dalek::{Signer, SigningKey};

        use crate::local_package::LocalPackageVerificationLevel;
        use crate::signature::{
            Ed25519ManifestVerifier, RFC8032_ALL_ZERO_SEED_PUBLIC_KEY, encode_hex_lower,
        };

        let root = unique_dir("ed25519-e2e");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        let updater_bin = app_dir.join("app-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let bin_bytes = b"real-ed25519-app-binary-v4".to_vec();
        let mut manifest = UpdateManifest {
            schema_version: 1,
            version: String::from("4.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x86_64"),
            published_at: String::from("2026-12-13T00:00:00Z"),
            full_package: None,
            components: Vec::new(),
            files: vec![ManifestFile {
                path: String::from("app.bin"),
                sha256: sha256_hex(&bin_bytes),
                size: bin_bytes.len() as u64,
                executable: true,
                component: String::from("app"),
                archive_url: String::from("https://releases.example.org/v4.0.0/app.bin"),
                archive_sha256: sha256_hex(&bin_bytes),
                archive_size: bin_bytes.len() as u64,
                compression: String::from("none"),
            }],
            deltas: Vec::new(),
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        };

        // 1. Unconfigured key degrades smoothly without forced signature verification
        let unsigned_zip = root.join("unsigned-v4.zip");
        fs::write(
            &unsigned_zip,
            build_test_zip(&[
                ("manifest.json", manifest.to_json_pretty().as_bytes()),
                ("app.bin", &bin_bytes),
            ]),
        )
        .unwrap();
        let coordinator = UpdateCoordinator::default();
        let req_unsigned = LocalPackageStageRequest {
            archive_path: unsigned_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: None,
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin.clone(),
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: None,
        };
        let report_unsigned = coordinator
            .stage_local_package(&req_unsigned, None)
            .unwrap();
        assert_eq!(
            report_unsigned.verification_level,
            LocalPackageVerificationLevel::LocalUnverified
        );

        // 2. RFC 8032 all-zero test seed public key is rejected
        let zero_hex = encode_hex_lower(&RFC8032_ALL_ZERO_SEED_PUBLIC_KEY);
        assert!(Ed25519ManifestVerifier::from_public_key_hex(Some(&zero_hex)).is_none());

        // 3. Valid Ed25519 key signs and verifies end-to-end
        let signing_key = SigningKey::from_bytes(&[0x5au8; 32]);
        let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
        let verifier = Arc::new(
            Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex))
                .expect("valid Ed25519 public key"),
        );
        let sig_hex = encode_hex_lower(
            &signing_key
                .sign(&manifest.canonical_signing_bytes())
                .to_bytes(),
        );
        manifest.signature_ed25519_hex = Some(sig_hex);

        let signed_zip = root.join("signed-v4.zip");
        fs::write(
            &signed_zip,
            build_test_zip(&[
                ("manifest.json", manifest.to_json_pretty().as_bytes()),
                ("app.bin", &bin_bytes),
            ]),
        )
        .unwrap();
        let req_signed = LocalPackageStageRequest {
            archive_path: signed_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: None,
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin.clone(),
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: None,
            signature_verifier: Some(verifier.clone()),
        };
        let report_signed = coordinator.stage_local_package(&req_signed, None).unwrap();
        assert_eq!(report_signed.target_version, "4.0.0");
        assert_eq!(
            report_signed.verification_level,
            LocalPackageVerificationLevel::SignedManifest
        );

        // 4. Tampered manifest is blocked by signature verification
        let mut tampered_manifest = manifest;
        tampered_manifest.version = String::from("4.0.1");
        let tampered_zip = root.join("tampered-v4.zip");
        fs::write(
            &tampered_zip,
            build_test_zip(&[
                (
                    "manifest.json",
                    tampered_manifest.to_json_pretty().as_bytes(),
                ),
                ("app.bin", &bin_bytes),
            ]),
        )
        .unwrap();
        let req_tampered = LocalPackageStageRequest {
            archive_path: tampered_zip,
            expected_executable_name: String::from("app.bin"),
            target_version: None,
            app_dir,
            updates_dir,
            updater_binary: updater_bin,
            relaunch_exe: root.join("app/app.bin"),
            expected_sha256: None,
            signature_verifier: Some(verifier),
        };
        assert!(matches!(
            coordinator.stage_local_package(&req_tampered, None),
            Err(UpdaterError::CoreUpdate(UpdateError::Signature(_)))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multifile_concurrent_staging_downloads_in_parallel_and_preserves_order() {
        use std::sync::atomic::AtomicUsize;

        struct ConcurrentCountingFetcher {
            inner: MemoryFetcher,
            in_flight: AtomicUsize,
            max_in_flight: AtomicUsize,
            delay: std::time::Duration,
        }

        impl ArtifactFetcher for ConcurrentCountingFetcher {
            fn fetch_bytes(
                &self,
                url: &str,
                cancel_flag: Option<Arc<AtomicBool>>,
                on_chunk: Option<DownloadChunkCallback<'_>>,
            ) -> UpdaterResult<HttpDownloadResponse> {
                if !url.ends_with(".json") {
                    let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(self.delay);
                    let res = self.inner.fetch_bytes(url, cancel_flag, on_chunk);
                    self.in_flight.fetch_sub(1, Ordering::SeqCst);
                    return res;
                }
                self.inner.fetch_bytes(url, cancel_flag, on_chunk)
            }
        }

        let root = unique_dir("multifile-concurrent");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();
        let updater_bin = root.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let base_url = "https://releases.example.org/v3.0.0";
        let mut inner = MemoryFetcher::new();
        let mut manifest_files = Vec::new();
        for idx in 0..4 {
            let name = format!("module-{idx}.bin");
            let data = format!("payload-content-for-module-{idx}").into_bytes();
            let sha = sha256_hex(&data);
            let url = format!("{base_url}/{name}");
            inner = inner.insert(url.clone(), data.clone());
            manifest_files.push(ManifestFile {
                path: name,
                component: String::from("core"),
                size: data.len() as u64,
                sha256: sha.clone(),
                executable: idx == 0,
                archive_url: url,
                archive_size: data.len() as u64,
                archive_sha256: sha,
                compression: String::from("none"),
            });
        }

        let manifest = UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("3.0.0"),
            platform: String::from("linux-x64"),
            channel: String::from("stable"),
            published_at: String::from("2026-01-01T00:00:00Z"),
            components: vec![ComponentSpec {
                id: String::from("core"),
                immutable: false,
            }],
            files: manifest_files,
            deltas: Vec::new(),
            removed_files: Vec::new(),
            full_package: None,
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        };
        inner = inner.insert(
            format!("{base_url}/update-manifest-linux-x64.json"),
            manifest.to_json_pretty().into_bytes(),
        );

        let fetcher = ConcurrentCountingFetcher {
            inner,
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            delay: std::time::Duration::from_millis(60),
        };

        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from(base_url),
            manifest_url_override: None,
            current_version: String::from("2.0.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("module-0.bin"),
            signature_verifier: None,
            full_package_fallback: None,
            max_concurrent_downloads: 4,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let coordinator = UpdateCoordinator::default();
        let report = coordinator
            .stage_incremental_update(&fetcher, &req, None)
            .unwrap();

        assert!(
            fetcher.max_in_flight.load(Ordering::SeqCst) >= 2,
            "expected concurrent multi-file downloads, max_in_flight={}",
            fetcher.max_in_flight.load(Ordering::SeqCst)
        );
        assert_eq!(
            report.full_file_downloaded_paths,
            vec![
                "module-0.bin",
                "module-1.bin",
                "module-2.bin",
                "module-3.bin"
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn full_package_fallback_skips_unchanged_files_by_size_and_sha256() {
        let root = unique_dir("full-fallback-delta-skip");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(app_dir.join("assets")).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();

        let unchanged_bytes = b"identical-shared-library-bytes".to_vec();
        let old_app_bytes = b"old-app-binary-v1".to_vec();
        let new_app_bytes = b"new-app-binary-v2".to_vec();
        let same_len_diff_bytes = b"old-same-len-file".to_vec();
        let new_same_len_bytes = b"new-same-len-file".to_vec();
        let added_bytes = b"brand-new-asset".to_vec();

        fs::write(app_dir.join("assets/unchanged.dll"), &unchanged_bytes).unwrap();
        fs::write(app_dir.join("app.bin"), &old_app_bytes).unwrap();
        fs::write(app_dir.join("same_len.dat"), &same_len_diff_bytes).unwrap();

        let updater_bin = app_dir.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let pkg_bytes = b"mock-full-archive".to_vec();
        let pkg_url = "https://releases.example.org/v2.0.0/app-full.tar.gz";

        let fetcher = MemoryFetcher::new().insert(pkg_url, pkg_bytes.clone());
        let extractor = MemoryArchiveExtractor::new()
            .with_file("assets/unchanged.dll", unchanged_bytes)
            .with_file("app.bin", new_app_bytes)
            .with_file("same_len.dat", new_same_len_bytes)
            .with_file("added.dat", added_bytes)
            .with_file(PORTABLE_MARKER_FILE_NAME, b"marker".to_vec());

        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from("https://releases.example.org/v2.0.0"),
            manifest_url_override: None,
            current_version: String::from("1.0.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            signature_verifier: None,
            full_package_fallback: Some(FullPackageFallback {
                target_version: String::from("2.0.0"),
                url: String::from(pkg_url),
                expected_sha256: sha256_hex(&pkg_bytes),
                size: pkg_bytes.len() as u64,
            }),
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let coordinator = UpdateCoordinator::default();
        let report = coordinator
            .stage_incremental_update_with_extractor(&fetcher, &extractor, &req, None)
            .unwrap();

        assert_eq!(report.skipped_count, 1);
        assert_eq!(report.delta.skipped_components, 1);
        assert!(
            !report
                .full_file_downloaded_paths
                .iter()
                .any(|p| p == "assets/unchanged.dll")
        );
        assert!(
            report
                .full_file_downloaded_paths
                .iter()
                .any(|p| p == "app.bin")
        );
        assert!(
            report
                .full_file_downloaded_paths
                .iter()
                .any(|p| p == "same_len.dat")
        );
        assert!(
            report
                .full_file_downloaded_paths
                .iter()
                .any(|p| p == "added.dat")
        );

        let manifest_raw = fs::read_to_string(&report.handoff.staged_manifest_path).unwrap();
        let staged_manifest: StagedTransactionManifest =
            serde_json::from_str(&manifest_raw).unwrap();
        let manifest_paths: Vec<&str> = staged_manifest
            .entries
            .iter()
            .map(|e| e.relative_path.as_str())
            .collect();
        assert!(!manifest_paths.contains(&"assets/unchanged.dll"));
        assert!(manifest_paths.contains(&"app.bin"));
        assert!(manifest_paths.contains(&"same_len.dat"));
        assert!(manifest_paths.contains(&"added.dat"));
        assert!(
            !report
                .staging_dir
                .join("extracted/assets/unchanged.dll")
                .exists()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_local_package_skips_unchanged_files_by_size_and_sha256() {
        let root = unique_dir("local-pkg-delta-skip");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(app_dir.join("res")).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();

        let unchanged_res = b"unchanged-resource-payload";
        let old_app = b"old-app-v1";
        let new_app = b"new-app-v2";
        let added_doc = b"release-notes";

        fs::write(app_dir.join("res/unchanged.dat"), unchanged_res).unwrap();
        fs::write(app_dir.join("app.bin"), old_app).unwrap();

        let updater_bin = app_dir.join("pengj-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let zip_bytes = build_test_zip(&[
            ("release-2.0.0/app.bin", new_app),
            ("release-2.0.0/res/unchanged.dat", unchanged_res),
            ("release-2.0.0/added.txt", added_doc),
            ("release-2.0.0/.portable", b"1"),
        ]);
        let zip_path = root.join("offline-2.0.0.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let req = LocalPackageStageRequest {
            archive_path: zip_path,
            expected_executable_name: String::from("app.bin"),
            target_version: Some(String::from("2.0.0")),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            expected_sha256: Some(sha256_hex(&zip_bytes)),
            signature_verifier: None,
        };

        let coordinator = UpdateCoordinator::default();
        let report = coordinator.stage_local_package(&req, None).unwrap();

        assert_eq!(report.skipped_count, 1);
        assert_eq!(report.staged_paths, vec!["added.txt", "app.bin"]);
        assert!(!report.staging_dir.join("files/res/unchanged.dat").exists());

        let manifest_raw = fs::read_to_string(&report.handoff.staged_manifest_path).unwrap();
        let staged_manifest: StagedTransactionManifest =
            serde_json::from_str(&manifest_raw).unwrap();
        let manifest_paths: Vec<&str> = staged_manifest
            .entries
            .iter()
            .map(|e| e.relative_path.as_str())
            .collect();
        assert_eq!(manifest_paths, vec!["added.txt", "app.bin"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_incremental_update_with_github_repo_verifies_assets_and_channels() {
        let root = unique_dir("github-discovery-check");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();
        let old_bin = b"app-v1.5.0".to_vec();
        fs::write(app_dir.join("app.bin"), &old_bin).unwrap();
        let updater_bin = app_dir.join("unbound-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        let releases_json = r#"[
            {
                "tag_name": "v2.0.0-draft",
                "draft": true,
                "prerelease": false,
                "assets": [
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v2.0.0-draft/update-manifest-linux-x64.json",
                        "size": 120
                    }
                ]
            },
            {
                "tag_name": "v1.6.0-rc.1",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "update-manifest-windows-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v1.6.0-rc.1/update-manifest-windows-x64.json",
                        "size": 256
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
                        "size": 256
                    },
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/unbound-ui/demo/releases/download/v1.5.0/update-manifest-linux-x64.json",
                        "size": 256
                    }
                ]
            }
        ]"#;

        let win_manifest = UpdateManifest {
            schema_version: 1,
            version: String::from("1.6.0-rc.1"),
            channel: String::from("preview"),
            platform: String::from("windows-x64"),
            published_at: String::from("2026-12-18T00:00:00Z"),
            components: Vec::new(),
            files: vec![unbound_updater_core::ManifestFile {
                path: String::from("app.bin"),
                component: String::from("core"),
                sha256: sha256_hex(b"app-v1.6.0-rc.1"),
                size: 15,
                executable: true,
                archive_url: String::from(
                    "https://github.com/unbound-ui/demo/releases/download/v1.6.0-rc.1/app.bin",
                ),
                archive_sha256: sha256_hex(b"app-v1.6.0-rc.1"),
                archive_size: 15,
                compression: String::from("none"),
            }],
            deltas: Vec::new(),
            removed_files: Vec::new(),
            full_package: None,
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        };

        let fetcher = MemoryFetcher::new()
            .insert(
                "https://api.github.com/repos/unbound-ui/demo/releases?per_page=20",
                releases_json.as_bytes().to_vec(),
            )
            .insert(
                "https://github.com/unbound-ui/demo/releases/download/v1.6.0-rc.1/update-manifest-windows-x64.json",
                win_manifest.to_json_pretty().into_bytes(),
            );

        let base_req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from(
                "https://github.com/unbound-ui/demo/releases/latest/download",
            ),
            manifest_url_override: None,
            current_version: String::from("1.5.0"),
            app_dir: app_dir.clone(),
            updates_dir: updates_dir.clone(),
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            signature_verifier: None,
            full_package_fallback: None,
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: Some(String::from("unbound-ui/demo")),
            channel: ReleaseChannel::Preview,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        // 1. Linux 在 Preview 通道遇到 Windows 已发但 Linux 仍在编译 -> 静默返回 UpToDate，绝不报错
        let coordinator = UpdateCoordinator::default();
        let linux_summary = coordinator
            .check_incremental_update(&fetcher, &base_req, None)
            .expect("linux preview check should silently succeed as UpToDate");
        assert!(!linux_summary.update_available);
        assert_eq!(coordinator.phase(), CoordinatorPhase::UpToDate);

        // 2. Windows 在 Preview 通道正常发现 v1.6.0-rc.1
        let mut win_req = base_req.clone();
        win_req.target_platform = String::from("windows-x64");
        let win_summary = coordinator
            .check_incremental_update(&fetcher, &win_req, None)
            .expect("windows preview check should discover v1.6.0-rc.1");
        assert!(win_summary.update_available);
        assert_eq!(win_summary.target_version, "1.6.0-rc.1");

        // 3. Windows 在 Stable 通道忽略 Preview，静默返回 UpToDate
        let mut win_stable_req = win_req;
        win_stable_req.channel = ReleaseChannel::Stable;
        let stable_summary = coordinator
            .check_incremental_update(&fetcher, &win_stable_req, None)
            .expect("windows stable check should ignore preview");
        assert!(!stable_summary.update_available);
        assert_eq!(coordinator.phase(), CoordinatorPhase::UpToDate);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_incremental_update_treats_manifest_404_as_up_to_date_without_network_error() {
        let root = unique_dir("manifest-404-up-to-date");
        let app_dir = root.join("app");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&updates_dir).unwrap();
        let updater_bin = app_dir.join("unbound-updater");
        fs::write(&updater_bin, b"updater").unwrap();

        struct NotFoundFetcher;
        impl ArtifactFetcher for NotFoundFetcher {
            fn fetch_bytes(
                &self,
                url: &str,
                _cancel_flag: Option<Arc<AtomicBool>>,
                _on_chunk: Option<DownloadChunkCallback<'_>>,
            ) -> UpdaterResult<HttpDownloadResponse> {
                Err(UpdaterError::http_status(
                    format!("http status 404 from `{url}`"),
                    404,
                ))
            }
        }

        let req = IncrementalUpdateRequest {
            target_platform: String::from("linux-x64"),
            asset_base_url: String::from(
                "https://github.com/unbound-ui/demo/releases/latest/download",
            ),
            manifest_url_override: None,
            current_version: String::from("1.5.0"),
            app_dir: app_dir.clone(),
            updates_dir,
            updater_binary: updater_bin,
            relaunch_exe: app_dir.join("app.bin"),
            signature_verifier: None,
            full_package_fallback: None,
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_FILES,
            max_connections_per_file: DEFAULT_DOWNLOAD_CONNECTIONS,
            concurrency: None,
            github_repo: None,
            channel: ReleaseChannel::Stable,
            channel_index_urls: Vec::new(),
            discovery_high_water_path: None,
        };

        let coordinator = UpdateCoordinator::default();
        let summary = coordinator
            .check_incremental_update(&NotFoundFetcher, &req, None)
            .expect("manifest 404 must not fail as network error");
        assert!(!summary.update_available);
        assert_eq!(summary.target_version, "1.5.0");
        assert_eq!(coordinator.phase(), CoordinatorPhase::UpToDate);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn download_telemetry_excludes_multi_slot_resume_baselines_and_debounces_sources() {
        let t0 = Instant::now();
        // 槽位 0 已有 50 MB 存量，槽位 1 已有 30 MB 存量
        let mut telemetry = DownloadTelemetry::new(t0, vec![Some(50_000_000), Some(30_000_000)]);

        // 恢复瞬间（10ms）两个槽位仅分别新增 100 KB，速率必须保持 0（小于最小采样窗口）
        let (speed0, dom0, count0) = telemetry.record_at(
            0,
            50_100_000,
            Some("Mirror A"),
            t0 + std::time::Duration::from_millis(10),
        );
        assert_eq!(speed0, 0);
        assert_eq!(dom0.as_deref(), Some("Mirror A"));
        assert_eq!(count0, 1);

        // 200ms 后槽位 1 从直连原站（None）新增 100 KB -> 本次会话总新增 200 KB，速率应为 1_000_000 B/s
        // 而非计入 80 MB 存量字节的 401_000_000 B/s；同时仍在 1.5s 防抖窗口内，主导源保持 Mirror A，活跃源为 2
        let (speed1, dom1, count1) = telemetry.record_at(
            1,
            30_100_000,
            None,
            t0 + std::time::Duration::from_millis(200),
        );
        assert_eq!(speed1, 1_000_000);
        assert_eq!(dom1.as_deref(), Some("Mirror A"));
        assert_eq!(count1, 2);

        // 槽位 0 回退重置（模拟差分降级单文件归档）不计入负向或虚高增量
        let (speed2, _, _) =
            telemetry.record_at(0, 0, None, t0 + std::time::Duration::from_millis(400));
        assert!(speed2 <= 1_000_000);
    }

    #[test]
    fn download_telemetry_locks_first_chunk_when_no_part_file_baseline_exists() {
        let t0 = Instant::now();
        let mut telemetry = DownloadTelemetry::new(t0, vec![None]);

        // 无侧文件基线时首次回调锁定 20 MB，速率为 0
        let (speed0, dom0, count0) = telemetry.record_at(
            0,
            20_000_000,
            Some("Mirror Fast"),
            t0 + std::time::Duration::from_millis(200),
        );
        assert_eq!(speed0, 0);
        assert_eq!(dom0.as_deref(), Some("Mirror Fast"));
        assert_eq!(count0, 1);

        // 500ms 后再新增 500 KB -> 速率为 1_000_000 B/s
        let (speed1, _, _) = telemetry.record_at(
            0,
            20_500_000,
            Some("Mirror Fast"),
            t0 + std::time::Duration::from_millis(700),
        );
        assert_eq!(speed1, 1_000_000);
    }

    #[cfg(unix)]
    #[test]
    fn collect_extracted_entries_rejects_symlink_without_following() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "unbound_updater_collect_symlink_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let outside = root.join("outside");
        let extracted = root.join("extracted");
        let app_dir = root.join("app");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&extracted).unwrap();
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(outside.join("secret.txt"), b"outside-secret").unwrap();
        symlink(&outside, extracted.join("escape_dir")).unwrap();

        let mut entries = Vec::new();
        let mut paths = Vec::new();
        let mut skipped = 0usize;
        let err = collect_extracted_entries_excluding_portable(
            &extracted,
            &extracted,
            &app_dir,
            &mut entries,
            &mut paths,
            &mut skipped,
        )
        .unwrap_err();
        assert!(
            matches!(err, UpdaterError::CoreUpdate(UpdateError::UnsafePath(_))),
            "expected UnsafePath when symlink exists in extracted dir, got {err:?}"
        );
        assert!(entries.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_full_package_archive_name_strips_query_and_blocks_unsafe_names() {
        assert_eq!(
            sanitize_full_package_archive_name(
                "https://cdn.example.com/releases/app-v2.tar.gz?token=abc#frag"
            ),
            "app-v2.tar.gz"
        );
        assert_eq!(
            sanitize_full_package_archive_name("https://cdn.example.com/releases/app.zip"),
            "app.zip"
        );
        for bad in [
            "https://cdn.example.com/..",
            "https://cdn.example.com/CON.zip",
            "https://cdn.example.com/sub\\..\\evil.zip",
            "https://cdn.example.com/",
        ] {
            assert_eq!(
                sanitize_full_package_archive_name(bad),
                "full-package.tar.gz",
                "expected safe fallback for `{bad}`"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn recreate_clean_staging_dir_refuses_symlink_without_mutating_target() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "unbound_staging_symlink_guard_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let target = root.join("precious");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();
        let staging_link = root.join("staging_v1");
        symlink(&target, &staging_link).unwrap();

        let err = recreate_clean_staging_dir(&staging_link).unwrap_err();
        assert!(
            matches!(err, UpdaterError::CoreUpdate(UpdateError::UnsafePath(_))),
            "expected UnsafePath for symlink staging dir, got {err:?}"
        );
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");

        let _ = fs::remove_dir_all(&root);
    }
}
