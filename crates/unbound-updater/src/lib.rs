//! `unbound-updater` —— 与 UI 框架解耦的跨平台增量更新引擎、共享网络档案与镜像传输层。
//!
//! 本 crate 基于零依赖核心 [`unbound_updater_core`] 构建，不依赖任何 UI crate，向桌面应用与后台服务提供四大能力：
//! 1. [`network`]：跨应用共享网络档案（[`SharedNetworkProfile`]）、代理配置（[`NetworkProxyConfig`]）、
//!    受控内置公开 HTTPS GitHub 镜像预设与会话降权防环路 URL 镜像重写引擎（[`UrlMirrorRule`]、
//!    [`MirrorHealthTracker`]）及支持多线程 HTTP `Range` 断点续传与竞速回退的出站传输客户端（[`MirrorHttpClient`]）；
//! 2. [`engine`]：基于 `unbound-updater-core` 的严格单槽防重入增量更新协调器（[`UpdateCoordinator`]），
//!    支持手动下载链接推导（[`UpdateDownloadLinks`]）、持久化下载缓存分离、暂停/恢复状态机、
//!    `immutable` 组件跳过、`.pjdelta` 差分还原、单文件归档回退、整包兜底（排除 `.portable`）、
//!    SHA-256 与可选 Ed25519 验签及隔离暂存；
//! 3. [`local_package`]：本地离线安装包（`.zip` / `.tar.gz` / `.tgz`）防路径穿越解包、单层包装目录剥离、
//!    `.portable` 排除与三级安全校验暂存（[`LocalPackageVerificationLevel`]）；
//! 4. [`handoff`]：延迟重启交接协议（[`PendingUpdateHandoff`]）、三类安装目录权限边界判定
//!    （[`InstallCapability`]）与退出临界区外部更新器拉起器（Windows 受保护目录走 UAC 提权）。

pub mod discovery;
pub mod engine;
pub mod error;
pub mod handoff;
pub mod local_package;
pub mod network;
pub mod progress;
pub mod signature;

pub use discovery::{
    DEFAULT_CHANNEL_INDEX_TAG, DEFAULT_DISCOVERY_AGGREGATION_WINDOW_MS,
    DISCOVERY_HIGH_WATER_MARK_FILE_NAME, DiscoveredRelease, DiscoveryHighWaterStore,
    DiscoverySource, GITHUB_RELEASES_API_PER_PAGE, MultiSourceDiscoveryOptions,
    ReleaseDiscoveryCache, discover_github_release, discover_github_release_from_api_url,
    discover_release_multi_source, discover_release_multi_source_with_cache,
    github_default_channel_index_url, github_latest_platform_manifest_url,
    github_release_download_base_url, github_releases_api_url, platform_manifest_asset_name,
    select_ready_release_for_platform, shared_release_discovery_cache,
};
pub use engine::{
    ActiveJobHandle, ArtifactFetcher, CoordinatorPhase, DEFAULT_MANIFEST_CACHE_TTL,
    DEFAULT_MAX_CONCURRENT_FILES, FullPackageFallback, IncrementalUpdateRequest, JobTerminalState,
    MAX_CONCURRENT_FILES, MirrorArtifactFetcher, StagedUpdateReport, UpdateCheckSummary,
    UpdateCoordinator, UpdateDeltaMetrics, UpdateDownloadLinks, derive_github_release_page_url,
    version_downloads_dir, version_staging_dir,
};
pub use error::{UpdaterError, UpdaterResult};
pub use handoff::{
    DEFAULT_HANDOFF_TTL_SECS, DEFAULT_UPDATER_LOG_FILE_NAME, DEFAULT_WAIT_TIMEOUT_MS,
    ExternalUpdaterLaunchPlan, HANDOFF_SCHEMA_VERSION, InstallCapability, LEGACY_RUNNER_PREFIX,
    LEGACY_TMP_DIR_NAME, PENDING_HANDOFF_FILE_NAME, PORTABLE_MARKER_FILE_NAME,
    PendingUpdateHandoff, ProcessLauncher, ROLLBACK_BACKUP_DIR_NAME, STAGED_MANIFEST_FILE_NAME,
    StagedReplacementEntry, StagedTransactionManifest, SystemProcessLauncher,
    WINDOWS_ELEVATED_SHOW_CMD, build_rollback_backup_dir, classify_install_capability,
    cleanup_legacy_updater_artifacts, commit_and_launch_updater, current_unix_secs,
    detect_install_capability, format_windows_command_line, prepare_external_updater_launch,
    run_exit_handoff,
};
pub use local_package::{
    LocalPackageArchiveFormat, LocalPackageStageReport, LocalPackageStageRequest,
    LocalPackageVerificationLevel,
};
pub use network::{
    BUILTIN_GITHUB_MATCH_HOSTS, BUILTIN_GITHUB_MIRROR_ID_PREFIX,
    BUILTIN_GITHUB_RELEASE_MATCH_HOSTS, BackoffSleeper, ConnectivityCheckResult,
    ConnectivityCheckStatus, DEFAULT_CANDIDATE_MAX_RETRIES, DEFAULT_DOWNLOAD_CONNECTIONS,
    DEFAULT_GITHUB_PROBE_ORIGIN_URL, DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL,
    DEFAULT_LOW_SPEED_LIMIT_BPS, DEFAULT_LOW_SPEED_WINDOW_SECS, DEFAULT_MANUAL_DOWNLOAD_THREADS,
    DEFAULT_MAX_REDIRECTS, DEFAULT_MIN_CHUNKED_BYTES, DEFAULT_MIRROR_COOLDOWN_SECS,
    DEFAULT_MIRROR_FAILURE_THRESHOLD, DEFAULT_MIRROR_RACE_TTL_SECS, DEFAULT_NETWORK_NAMESPACE,
    DEFAULT_ORIGIN_FAST_THRESHOLD_MS, DEFAULT_RACE_PROBE_BYTES, DEFAULT_RACE_TIMEOUT_SECS,
    DEFAULT_RETRY_BASE_DELAY_MS, DEFAULT_RETRY_MAX_DELAY_MS, DEFAULT_TIMEOUT_SECS,
    DetectedSystemProxy, DownloadChunkCallback, DownloadConcurrencyMode, ENV_NETWORK_NAMESPACE,
    ENV_NETWORK_PROFILE_PATH, ENV_REGION_HINT, FORCED_LOOPBACK_NO_PROXY, FileDownloadResponse,
    GlobalConcurrencyBudget, GlobalConcurrencyPermit, HttpDownloadResponse, LocalRegionHint,
    MAX_DOWNLOAD_CONNECTIONS, MAX_DOWNLOAD_THREADS, MAX_SIGNED_MIRROR_RULES,
    MAX_SIGNED_MIRRORS_BYTES, MAX_TIMEOUT_SECS, MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS,
    MIN_MANUAL_DOWNLOAD_THREADS, MIN_TIMEOUT_SECS, ManualProxyEndpoint, MirrorHealthRecord,
    MirrorHealthTier, MirrorHealthTracker, MirrorHttpClient, MirrorLatencyBand, MirrorProbeResult,
    MirrorRaceCache, MirrorRaceCacheEntry, MirrorRaceMeasurement, MirrorRequestOptions,
    MirrorRoutingMode, MirrorRuleMode, NETWORK_PROFILE_FILE_NAME, NETWORK_PROFILE_SCHEMA_VERSION,
    NETWORK_PROFILE_SCHEMA_VERSION_V1, NETWORK_PROFILE_SCHEMA_VERSION_V2,
    NETWORK_PROFILE_SCHEMA_VERSION_V3, NetworkDownloadConfig, NetworkProfileMode,
    NetworkProfileStore, NetworkProxyConfig, ParsedContentRange, ProxyAuth, ProxyMode,
    ProxyProtocol, ResolvedDownloadConcurrency, ResumableChunkMeta, ResumableDownloadRequest,
    ResumablePartMeta, RetryPolicy, RewrittenCandidate, SIGNED_MIRRORS_SCHEMA_VERSION,
    SharedNetworkProfile, SignedMirrorCatalog, UrlMirrorRule, WinInetProxySettings,
    build_reqwest_client, build_rewrite_candidates, build_rewrite_candidates_with_health,
    build_rewrite_candidates_with_health_at, classify_region_from_signals,
    detect_local_region_hint, detect_system_proxy, format_detected_system_proxy, is_loopback_host,
    is_same_origin, parse_content_range, parse_retry_after_header, parse_wininet_proxy_settings,
    part_file_path, part_meta_path, rank_race_measurements, redact_proxy_url,
    resolve_shared_profile_path, sanitize_http_user_agent, shared_mirror_race_cache,
    sort_rules_by_latency, strip_sensitive_auth_headers, write_file_atomic_private,
};
pub use progress::{
    DEFAULT_PROGRESS_MIN_DELTA, DEFAULT_PROGRESS_THROTTLE_INTERVAL, ProgressSink,
    ThrottledProgressReporter, UpdateProgressPhase, UpdateProgressSnapshot,
};
pub use signature::{
    ENV_RELEASE_ED25519_PUBLIC_KEY_HEX, Ed25519ManifestVerifier, RFC8032_ALL_ZERO_SEED_PUBLIC_KEY,
    resolve_configured_release_key, resolve_configured_release_key_with_policy,
};

// 重导出 unbound-updater-core 核心清单、版本、通道索引与通用外部更新器配置类型，便于宿主复用
pub use unbound_updater_core::{
    CHANNEL_INDEX_FILENAME, CHANNEL_INDEX_SCHEMA_VERSION, ChannelEntry, ChannelIndex,
    ChannelPlatformAsset, ExternalUpdaterOptions, ManifestSignatureVerifier, ReleaseAsset,
    ReleaseChannel, ReleaseMetadata, SemVer, UpdateManifest, VersionPolicy,
    cleanup_rollback_backups, cleanup_stale_backup_dirs, parse_and_verify_channel_index,
    parse_github_releases_json,
};

pub use unbound_updater_core as core;
