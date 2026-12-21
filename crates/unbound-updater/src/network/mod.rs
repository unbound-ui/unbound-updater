//! 跨应用共享网络档案、代理配置、受控内置镜像重写引擎与统一出站传输客户端。

pub mod mirror;
pub mod profile;
pub mod proxy;
pub mod remote_mirrors;
pub mod transport;

pub use mirror::{
    BUILTIN_GITHUB_MATCH_HOSTS, BUILTIN_GITHUB_MIRROR_ID_PREFIX,
    BUILTIN_GITHUB_RELEASE_MATCH_HOSTS, DEFAULT_GITHUB_PROBE_ORIGIN_URL,
    DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL, DEFAULT_MIRROR_COOLDOWN_SECS,
    DEFAULT_MIRROR_FAILURE_THRESHOLD, DEFAULT_MIRROR_RACE_TTL_SECS,
    DEFAULT_ORIGIN_FAST_THRESHOLD_MS, ENV_REGION_HINT, LocalRegionHint, MirrorHealthRecord,
    MirrorHealthTier, MirrorHealthTracker, MirrorLatencyBand, MirrorPresetCategory,
    MirrorProbeResult, MirrorRaceCache, MirrorRaceCacheEntry, MirrorRaceMeasurement,
    MirrorRoutingMode, MirrorRuleMode, MirrorRuleValidationCode, MirrorRuleValidationError,
    MirrorRuleValidationField, MirrorSourcePreset, RewrittenCandidate,
    SUPPORTED_PATH_TEMPLATE_PLACEHOLDERS, UrlMirrorRule, build_rewrite_candidates,
    build_rewrite_candidates_with_health, build_rewrite_candidates_with_health_at,
    classify_region_from_signals, detect_local_region_hint, expand_path_template, is_same_origin,
    mirror_operator_key, rank_race_measurements, select_diverse_race_candidates,
    sort_rules_by_latency, supplement_builtin_mirrors, validate_mirror_target,
    validate_path_template,
};
pub use profile::{
    DEFAULT_MANUAL_DOWNLOAD_THREADS, DEFAULT_NETWORK_NAMESPACE, DownloadConcurrencyMode,
    ENV_NETWORK_NAMESPACE, ENV_NETWORK_PROFILE_PATH, MAX_DOWNLOAD_THREADS,
    MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS, MIN_MANUAL_DOWNLOAD_THREADS, NETWORK_PROFILE_FILE_NAME,
    NETWORK_PROFILE_SCHEMA_VERSION, NETWORK_PROFILE_SCHEMA_VERSION_V1,
    NETWORK_PROFILE_SCHEMA_VERSION_V2, NETWORK_PROFILE_SCHEMA_VERSION_V3, NetworkDownloadConfig,
    NetworkProfileMode, NetworkProfileStore, ResolvedDownloadConcurrency, SharedNetworkProfile,
    resolve_shared_profile_path, write_file_atomic_private,
};
pub use proxy::{
    DEFAULT_TIMEOUT_SECS, DetectedSystemProxy, FORCED_LOOPBACK_NO_PROXY, MAX_TIMEOUT_SECS,
    MIN_TIMEOUT_SECS, ManualProxyEndpoint, NetworkProxyConfig, ProxyAuth, ProxyMode, ProxyProtocol,
    WinInetProxySettings, detect_system_proxy, format_detected_system_proxy, is_loopback_host,
    parse_wininet_proxy_settings, redact_proxy_url,
};
pub use remote_mirrors::{
    MAX_SIGNED_MIRROR_RULES, MAX_SIGNED_MIRRORS_BYTES, SIGNED_MIRRORS_SCHEMA_VERSION,
    SignedMirrorCatalog,
};
pub use transport::{
    BackoffSleeper, ConnectivityCheckResult, ConnectivityCheckStatus, ConnectivityLayerProbe,
    DEFAULT_CANDIDATE_MAX_RETRIES, DEFAULT_DISCOVERY_MAX_RETRIES, DEFAULT_DISCOVERY_TIMEOUT_SECS,
    DEFAULT_DOWNLOAD_CONNECTIONS, DEFAULT_LOW_SPEED_LIMIT_BPS, DEFAULT_LOW_SPEED_WINDOW_SECS,
    DEFAULT_MAX_REDIRECTS, DEFAULT_MIN_CHUNKED_BYTES, DEFAULT_RACE_PROBE_BYTES,
    DEFAULT_RACE_TIMEOUT_SECS, DEFAULT_RETRY_BASE_DELAY_MS, DEFAULT_RETRY_MAX_DELAY_MS,
    DownloadChunkCallback, ExpectedContentKind, FileDownloadResponse, GlobalConcurrencyBudget,
    GlobalConcurrencyPermit, HttpDownloadResponse, MAX_DOWNLOAD_CONNECTIONS, MirrorHttpClient,
    MirrorRequestOptions, ParsedContentRange, ResumableChunkMeta, ResumableDownloadRequest,
    ResumablePartMeta, RetryPolicy, build_reqwest_client, detect_suspected_hijack,
    is_html_content_type, looks_like_html_prefix, parse_content_range, parse_retry_after_header,
    part_file_path, part_meta_path, sanitize_http_user_agent, shared_mirror_race_cache,
    strip_sensitive_auth_headers,
};
