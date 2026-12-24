//! 统一出站 HTTP 传输客户端工厂（[`MirrorHttpClient`]）、302 链防环重写、
//! 单流 HTTP `Range` 磁盘断点续传、指数退避重试、认证头剥离与手动只读镜像探针测速。
//!
//! 本模块既服务于 `UpdateCoordinator` 增量下载，也可直接暴露给宿主应用的其他资产/扩展下载器，
//! 使全应用共享同一套 [`SharedNetworkProfile`] 代理与镜像策略：
//! - 严格禁用 `reqwest` 自动重定向，由本引擎显式驱动 302 重定向链以支持跳后镜像续配与防环；
//! - 只要发生镜像重写或跨域重定向，强制剥离 `Authorization`、`Cookie` 与 `Proxy-Authorization` 请求头；
//! - 仅对显式声明 `allow_mirror = true` 的公开只读请求启用镜像重写；
//! - 结合 [`MirrorHealthTracker`] 对会话内连续失败镜像自动降权与临时熔断回退；
//! - 通过 [`MirrorHttpClient::download_to_file_resumable`] 支持 `<dest>.part` 与 `<dest>.part.meta.json`
//!   单流磁盘断点续传、跨镜像总长度校验、单候选指数退避重试及终态 SHA-256 强制校验；
//! - 镜像测速仅由调用方手动触发，采用 `HEAD` 回退 `Range: bytes=0-0` `GET`，严禁后台静默轮询。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Method;
use reqwest::blocking::Client;
use reqwest::header::{
    ACCEPT_RANGES, AUTHORIZATION, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, HeaderMap, HeaderName,
    HeaderValue, IF_RANGE, LAST_MODIFIED, LOCATION, PROXY_AUTHORIZATION, RANGE, RETRY_AFTER,
    TRANSFER_ENCODING, USER_AGENT,
};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use unbound_updater_core::{UpdateError, sha256_file_and_len};
use url::Url;

use crate::error::{UpdaterError, UpdaterResult};
use crate::network::mirror::{
    DEFAULT_GITHUB_PROBE_ORIGIN_URL, LocalRegionHint, MirrorHealthTracker, MirrorLatencyBand,
    MirrorProbeResult, MirrorRaceCache, MirrorRaceMeasurement, MirrorRoutingMode, UrlMirrorRule,
    build_rewrite_candidates_with_health, detect_local_region_hint, is_same_origin,
    select_diverse_race_candidates,
};
use crate::network::profile::{
    ResolvedDownloadConcurrency, SharedNetworkProfile, read_file_bounded_no_symlink,
    write_file_atomic_private,
};
use unbound_updater_core::ManifestSignatureVerifier;

use crate::network::proxy::{NetworkProxyConfig, ProxyMode, detect_system_proxy, is_loopback_host};
use crate::network::remote_mirrors::SignedMirrorCatalog;

/// 默认最大 HTTP 重定向跳数。
pub const DEFAULT_MAX_REDIRECTS: usize = 10;

/// 单文件多线程 HTTP `Range` 分片下载默认并发连接数。
pub const DEFAULT_DOWNLOAD_CONNECTIONS: usize = 1;

/// 单文件多线程 HTTP `Range` 分片下载允许的最大并发连接数上限。
pub const MAX_DOWNLOAD_CONNECTIONS: usize = 16;

/// 单文件多线程 HTTP `Range` 分片下载允许的最大单文件预分配体积上限（16 GiB，防止恶意超大 `Content-Length` 触发磁盘 DoS）。
const MAX_CHUNKED_DOWNLOAD_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// 内存直读 JSON 响应体安全上限（16 MiB，防恶意镜像流式灌爆内存）。
const MAX_IN_MEMORY_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// 内存直读通用响应体安全上限（256 MiB，防恶意远端无上限流式 OOM）。
const MAX_IN_MEMORY_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

/// 断点续传 `.part.meta.json` 元信息文件体积上限（64 KiB）。
const MAX_PART_META_BYTES: usize = 64 * 1024;

/// 触发单文件多线程分片下载的最小体积阈值（默认 4 MiB；更小文件直接单流下载避免探测开销）。
pub const DEFAULT_MIN_CHUNKED_BYTES: u64 = 4 * 1024 * 1024;

/// 按需并发竞速测速单候选拉取字节数（64 KiB：同时验证 206 Range 支持、TTFB 与真实回源吞吐）。
pub const DEFAULT_RACE_PROBE_BYTES: u64 = 64 * 1024;

/// 按需并发竞速测速单候选超时上限（秒）。
pub const DEFAULT_RACE_TIMEOUT_SECS: u64 = 4;

/// 发现与轻量元数据请求默认单候选超时上限（秒，避免 30s×3 串行卡死）。
pub const DEFAULT_DISCOVERY_TIMEOUT_SECS: u64 = 6;

/// 发现与轻量元数据请求默认单候选最大重试次数。
pub const DEFAULT_DISCOVERY_MAX_RETRIES: u32 = 1;

/// 运行时低速熔断默认最低吞吐阈值（200 KiB/s；持续低于该速率且存在备选时自动切换下一候选）。
pub const DEFAULT_LOW_SPEED_LIMIT_BPS: u64 = 200 * 1024;

/// 运行时低速熔断默认观察窗口时长（秒）。
pub const DEFAULT_LOW_SPEED_WINDOW_SECS: u64 = 5;

/// 单次按需并发竞速最多参与的候选总数（含直连原站）。
const MAX_RACE_CANDIDATES: usize = 6;

/// 发现类 GET 请求单波并发竞速的最大候选数（确保直连原站与多镜像并发竞争、任一成功即刻返回）。
const MAX_DISCOVERY_RACE_CONCURRENCY: usize = 4;

/// 获取进程级共享按需竞速缓存（供 `DefaultUpdaterBackend` 在检查更新与下载阶段复用 6 小时测速结果）。
#[must_use]
pub fn shared_mirror_race_cache() -> Arc<Mutex<MirrorRaceCache>> {
    static CACHE: OnceLock<Arc<Mutex<MirrorRaceCache>>> = OnceLock::new();
    Arc::clone(CACHE.get_or_init(|| Arc::new(Mutex::new(MirrorRaceCache::default()))))
}

/// 分片下载元信息落盘步长（每写入 256 KiB 持久化一次进度，兼顾断点精度与 I/O 开销）。
const CHUNK_META_PERSIST_STEP_BYTES: u64 = 256 * 1024;

/// 单候选失败后默认最大重试次数（默认 `3`，即单候选最多尝试 4 次）。
pub const DEFAULT_CANDIDATE_MAX_RETRIES: u32 = 3;

/// 指数退避默认基础间隔（毫秒）。
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 500;

/// 指数退避默认最大间隔上限（毫秒）。
pub const DEFAULT_RETRY_MAX_DELAY_MS: u64 = 10_000;

/// 默认退避轮询步长（毫秒），用于实时响应暂停与取消令牌。
const DEFAULT_RETRY_POLL_STEP_MS: u64 = 50;

/// 遵守 `Retry-After` 响应头时的安全最大等待上限（秒）。
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// 镜像手动探针测速允许跟随的最大 3xx 重定向跳数。
const MAX_PROBE_REDIRECTS: usize = 3;

/// 多候选失败诊断轨迹最多保留的条目数（有界防膨胀）。
const MAX_FAILURE_TRACE_ENTRIES: usize = 6;

/// 自适应模式默认最小可切分分片大小（1 MiB）。
const DEFAULT_MIN_SPLIT_SIZE: u64 = 1024 * 1024;

/// 自适应模式初始探测并发连接数。
const ADAPTIVE_INITIAL_CONNECTIONS: usize = 2;

/// 自适应控制环评估窗口（毫秒）。
const ADAPTIVE_WINDOW_MS: u64 = 750;

/// 吞吐梯度平台期阈值（低于 6% 视为未带来显著增益）。
const ADAPTIVE_PLATEAU_EPSILON: f64 = 0.06;

/// 连续多少个窗口未突破梯度阈值后锁定平台期。
const ADAPTIVE_PLATEAU_STREAK: u8 = 2;

/// 慢连接驱逐宽限期（秒）。
const STRAGGLER_GRACE_SECS: u64 = 4;

/// 慢连接驱逐相对于中位数速率的阈值比例。
const STRAGGLER_MEDIAN_RATIO: f64 = 0.2;

/// 单分片最大驱逐次数上限。
const MAX_CHUNK_EVICTIONS: u8 = 2;

/// ETA 计算时的最低速率下限（字节/秒），避免除零。
const MIN_ETA_FLOOR_BPS: f64 = 1024.0;

/// 单次流式下载块进度回调：`(已下载字节, 可选总字节, 当前命中镜像名称)`。
pub type DownloadChunkCallback<'a> = &'a mut dyn FnMut(u64, Option<u64>, Option<&str>);

/// 可注入的退避等待钩子（参数：等待时长、取消令牌、暂停令牌）。
///
/// 返回 `Ok(())` 表示等待完成；返回 `Err(UpdaterError::Cancelled | UpdaterError::Paused)` 表示提前中断。
pub type BackoffSleeper = Arc<
    dyn Fn(Duration, Option<&AtomicBool>, Option<&AtomicBool>) -> UpdaterResult<()> + Send + Sync,
>;

/// 单候选指数退避重试策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// 单候选失败后最多重试次数（`0` 表示不重试，默认 `2`）。
    pub max_retries: u32,
    /// 指数退避基础间隔（毫秒，默认 `500`）。
    pub base_delay_ms: u64,
    /// 指数退避最大间隔上限（毫秒，默认 `10_000`）。
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_CANDIDATE_MAX_RETRIES,
            base_delay_ms: DEFAULT_RETRY_BASE_DELAY_MS,
            max_delay_ms: DEFAULT_RETRY_MAX_DELAY_MS,
        }
    }
}

impl RetryPolicy {
    /// 面向发现与轻量元数据请求的收紧重试预设（避免长时间串行阻塞）。
    #[must_use]
    pub const fn discovery() -> Self {
        Self {
            max_retries: DEFAULT_DISCOVERY_MAX_RETRIES,
            base_delay_ms: 250,
            max_delay_ms: 1_500,
        }
    }

    /// 计算第 `retry_index`（从 0 开始）次重试的退避等待时长。
    ///
    /// 若服务端返回有效 `Retry-After` 则优先遵守（安全上限 `60 s`）；
    /// 否则执行 Full Jitter 指数退避：`random(0, min(max_delay_ms, base_delay_ms * 2^retry_index))`。
    #[must_use]
    pub fn compute_delay(
        &self,
        retry_index: u32,
        retry_after: Option<Duration>,
        jitter_seed: u64,
    ) -> Duration {
        if let Some(ra) = retry_after {
            let cap = Duration::from_secs(MAX_RETRY_AFTER_SECS);
            return ra.min(cap);
        }
        let shift = retry_index.min(10);
        let exp = self
            .base_delay_ms
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX));
        let max_ms = exp.min(self.max_delay_ms.max(self.base_delay_ms));
        if max_ms == 0 {
            return Duration::ZERO;
        }
        let mixed = splitmix64(jitter_seed);
        let jitter_ms = mixed % (max_ms.saturating_add(1));
        Duration::from_millis(jitter_ms.min(MAX_RETRY_AFTER_SECS * 1000))
    }
}

/// 轻量无依赖 splitmix64 伪随机混洗，用于 Full Jitter 退避防雷鸣效应。
fn splitmix64(mut x: u64) -> u64 {
    static NONCE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let seq = NONCE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    x = x.wrapping_add(seq ^ nanos);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// 期望的 HTTP 响应载荷类型（用于统一内容合法性与 HTML 劫持哨兵校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExpectedContentKind {
    /// 不限制载荷类型（默认）。
    #[default]
    Any,
    /// 期望 JSON 载荷（拒绝 HTML `Content-Type`、HTML 标签魔数、空响应与非 JSON 起始字节）。
    Json,
    /// 期望二进制制品或非 HTML 文本（拒绝 HTML `Content-Type` 与 HTML 标签魔数）。
    Binary,
}

/// 判断 `Content-Type` 是否为 HTML / XHTML（疑似 Captive Portal 或异常反代错误页）。
#[must_use]
pub fn is_html_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("text/html")
        || media_type.eq_ignore_ascii_case("application/xhtml+xml")
}

/// 剥离 UTF-8 BOM 与前导 ASCII 空白字节。
fn trim_leading_bom_and_ws(bytes: &[u8]) -> &[u8] {
    let after_bom = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let start = after_bom
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(after_bom.len());
    &after_bom[start..]
}

/// 判断字节前缀是否命中常见 HTML 标签魔数。
#[must_use]
pub fn looks_like_html_prefix(bytes: &[u8]) -> bool {
    let trimmed = trim_leading_bom_and_ws(bytes);
    let sample_len = trimmed.len().min(64);
    let prefix = &trimmed[..sample_len];
    const HTML_PREFIXES: &[&[u8]] = &[b"<!doctype html", b"<html", b"<head", b"<body", b"<script"];
    HTML_PREFIXES.iter().any(|needle| {
        prefix.len() >= needle.len() && prefix[..needle.len()].eq_ignore_ascii_case(needle)
    })
}

/// 统一响应内容劫持哨兵：命中异常 HTML / Captive Portal / 非法 JSON 结构时返回错误原因。
#[must_use]
pub fn detect_suspected_hijack(
    expected: ExpectedContentKind,
    content_type: Option<&str>,
    body: &[u8],
) -> Option<String> {
    if expected == ExpectedContentKind::Any {
        return None;
    }
    if is_html_content_type(content_type) {
        let media = content_type
            .and_then(|raw| raw.split(';').next())
            .map_or("text/html", str::trim);
        return Some(format!("unexpected HTML content-type `{media}`"));
    }
    if looks_like_html_prefix(body) {
        return Some(String::from(
            "response body starts with HTML markup instead of expected payload",
        ));
    }
    if expected == ExpectedContentKind::Json {
        let trimmed = trim_leading_bom_and_ws(body);
        if trimmed.is_empty() {
            return Some(String::from("expected JSON response body was empty"));
        }
        if !matches!(trimmed[0], b'{' | b'[') {
            return Some(String::from(
                "response body does not start with JSON object or array",
            ));
        }
    }
    None
}

/// 单次出站请求控制选项。
#[derive(Debug, Clone)]
pub struct MirrorRequestOptions {
    /// 是否允许对该公开只读请求应用镜像重写（默认 `false`，必须显式开启）。
    pub allow_mirror: bool,
    /// 可选附加 HTTP 请求头（镜像重写或跨域跳转时将自动剥离敏感认证头）。
    pub headers: HeaderMap,
    /// 最大重定向跳数（默认 `10`）。
    pub max_redirects: usize,
    /// 可选单次请求超时覆写（发现与竞速场景收紧超时，避免 30s×3 串行卡死）。
    pub timeout_override: Option<Duration>,
    /// 期望响应载荷类型（启用内容劫持哨兵校验）。
    pub expected_content: ExpectedContentKind,
    /// 是否对多候选（镜像池 + 原站）启用并发竞速，首个成功响应即刻返回并取消其余在途请求。
    pub race_candidates: bool,
    /// 可选取消令牌。
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// 可选暂停令牌（触发时立即中断下载并保留 `.part` 断点文件）。
    pub pause_flag: Option<Arc<AtomicBool>>,
    /// 可选重试计数器（供上层协调器在 `Failed` 态汇报累计重试次数）。
    pub retry_counter: Option<Arc<AtomicU32>>,
}

impl Default for MirrorRequestOptions {
    fn default() -> Self {
        Self {
            allow_mirror: false,
            headers: HeaderMap::new(),
            max_redirects: DEFAULT_MAX_REDIRECTS,
            timeout_override: None,
            expected_content: ExpectedContentKind::Any,
            race_candidates: false,
            cancel_flag: None,
            pause_flag: None,
            retry_counter: None,
        }
    }
}

impl MirrorRequestOptions {
    /// 构造面向公开只读资源、允许镜像重写的请求选项。
    #[must_use]
    pub fn public_read_only() -> Self {
        Self {
            allow_mirror: true,
            ..Self::default()
        }
    }

    /// 构造面向发现与轻量元数据请求的选项（启用镜像池、多候选并发竞速、收紧超时并开启内容劫持哨兵）。
    #[must_use]
    pub fn discovery_read_only(expected_content: ExpectedContentKind) -> Self {
        Self {
            allow_mirror: true,
            timeout_override: Some(Duration::from_secs(DEFAULT_DISCOVERY_TIMEOUT_SECS)),
            expected_content,
            race_candidates: true,
            ..Self::default()
        }
    }

    /// 设置是否对多候选启用并发竞速（首个成功即刻返回）。
    #[must_use]
    pub const fn with_race_candidates(mut self, race_candidates: bool) -> Self {
        self.race_candidates = race_candidates;
        self
    }

    /// 设置单次请求超时覆写。
    #[must_use]
    pub const fn with_timeout_override(mut self, timeout: Duration) -> Self {
        self.timeout_override = Some(timeout);
        self
    }

    /// 设置期望响应载荷类型（启用 HTML/结构劫持哨兵）。
    #[must_use]
    pub const fn with_expected_content(mut self, expected_content: ExpectedContentKind) -> Self {
        self.expected_content = expected_content;
        self
    }
}

/// 出站 HTTP 字节下载结果。
#[derive(Debug, Clone)]
pub struct HttpDownloadResponse {
    /// 最终响应体字节（`HTTP 304 Not Modified` 时为空）。
    pub bytes: Vec<u8>,
    /// 最终命中的 HTTP 状态码。
    pub status_code: u16,
    /// 最终实际请求的 URL。
    pub final_url: String,
    /// 最终命中的镜像规则名称（直连原站时为 `None`）。
    pub active_mirror_name: Option<String>,
    /// 响应头中的 `ETag` 值（若有，供条件请求 `If-None-Match` 缓存使用）。
    pub etag: Option<String>,
}

/// `<dest>.part.meta.json` 磁盘断点续传 sidecar 元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumablePartMeta {
    /// 原始制品 URL。
    pub origin_url: String,
    /// 最近一次响应的 `ETag`（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// 最近一次响应的强 `ETag`（拒绝弱 `W/"..."`，用于 `If-Range` 与跨分片校验）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strong_etag: Option<String>,
    /// 最近一次响应的 `Last-Modified`（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// 首探解析后的最终直连 URL（用于分片直连与签名过期回源重解析）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    /// 远端制品总字节数（若已知）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// 预期整文件小写十六进制 SHA-256（若调用方提供）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// 目标版本号（用于按版本缓存关联）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 最近一次写入该 `.part` 的镜像规则 ID（直连原站时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_mirror_id: Option<String>,
    /// 最近一次写入该 `.part` 的实际来源 URL（用于判定是否同源以决定是否附带 `If-Range`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_source_url: Option<String>,
    /// 多连接 HTTP `Range` 分片下载的各分片断点进度（单流下载时为空）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ResumableChunkMeta>,
}

/// 单个并发 HTTP `Range` 分片的持久化断点状态（闭区间 `[start, end]`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableChunkMeta {
    /// 分片起始字节偏移（含）。
    pub start: u64,
    /// 分片结束字节偏移（含）。
    pub end: u64,
    /// 本分片已落盘字节数（相对 `start` 的偏移）。
    pub downloaded: u64,
}

impl ResumableChunkMeta {
    /// 本分片总字节数。
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.end.saturating_sub(self.start).saturating_add(1)
    }

    /// 本分片是否为空。
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 本分片是否已全部落盘完成。
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.downloaded >= self.len()
    }
}

#[derive(Debug)]
struct BudgetInner {
    max_connections: usize,
    in_flight: usize,
}

/// 跨文件共享的全局 HTTP 并发连接预算控制器。
///
/// 用于约束多文件并发下载时全局总在途连接数不超过配置上限；
/// `Fixed(1)` 时应使用 `max_connections = 1` 确保全局峰值不超过 1 条连接。
#[derive(Debug)]
pub struct GlobalConcurrencyBudget {
    state: Mutex<BudgetInner>,
    available: Condvar,
}

/// 全局并发预算 RAII 许可（离开作用域时自动归还一个连接槽位）。
#[derive(Debug)]
pub struct GlobalConcurrencyPermit<'a> {
    budget: &'a GlobalConcurrencyBudget,
}

impl Drop for GlobalConcurrencyPermit<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .budget
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.in_flight = guard.in_flight.saturating_sub(1);
        self.budget.available.notify_one();
    }
}

impl GlobalConcurrencyBudget {
    /// 构造全局并发预算控制器（上限自动钳制至 `1..=MAX_DOWNLOAD_CONNECTIONS`）。
    #[must_use]
    pub fn new(max_connections: usize) -> Self {
        Self {
            state: Mutex::new(BudgetInner {
                max_connections: max_connections.clamp(1, MAX_DOWNLOAD_CONNECTIONS),
                in_flight: 0,
            }),
            available: Condvar::new(),
        }
    }

    /// 返回当前预算上限。
    #[must_use]
    pub fn max_connections(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .max_connections
    }

    /// 返回当前在途连接数。
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .in_flight
    }

    /// 尝试非阻塞获取一个连接许可；预算已满时返回 `None`。
    #[must_use]
    pub fn try_acquire(&self) -> Option<GlobalConcurrencyPermit<'_>> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.in_flight < guard.max_connections {
            guard.in_flight += 1;
            Some(GlobalConcurrencyPermit { budget: self })
        } else {
            None
        }
    }

    /// 阻塞等待并获取一个连接许可。
    #[must_use]
    pub fn acquire_blocking(&self) -> GlobalConcurrencyPermit<'_> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.in_flight >= guard.max_connections {
            guard = self
                .available
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        guard.in_flight += 1;
        GlobalConcurrencyPermit { budget: self }
    }
}

/// 磁盘流式断点续传下载请求参数。
#[derive(Debug, Clone)]
pub struct ResumableDownloadRequest {
    /// 最终目标落盘路径（下载中写入 `<dest>.part`，校验通过后原子重命名为 `dest_path`）。
    pub dest_path: PathBuf,
    /// 预期整文件小写十六进制 SHA-256（若提供则在下载终态强制校验；续传失败时自动删 `.part` 干净重下 1 次）。
    pub expected_sha256: Option<String>,
    /// 可选预期总字节数。
    pub expected_total_bytes: Option<u64>,
    /// 可选目标版本号（写入 sidecar 元信息）。
    pub version: Option<String>,
    /// 出站请求控制选项。
    pub options: MirrorRequestOptions,
    /// 单候选指数退避重试策略。
    pub retry_policy: RetryPolicy,
    /// 单文件并发 HTTP `Range` 分片连接数（`1` 表示纯单流；默认 [`DEFAULT_DOWNLOAD_CONNECTIONS`]）。
    pub max_connections: usize,
    /// 运行时下载并发策略（默认 `Adaptive` 按设备自动定上限；兼容旧字段 `max_connections`）。
    pub concurrency: ResolvedDownloadConcurrency,
    /// 可选跨文件共享的全局并发连接预算控制器。
    pub global_budget: Option<Arc<GlobalConcurrencyBudget>>,
    /// 触发单文件分片并发下载的最小文件体积阈值（默认 [`DEFAULT_MIN_CHUNKED_BYTES`]）。
    pub min_chunked_bytes: u64,
}

impl ResumableDownloadRequest {
    /// 构造公开只读制品的默认断点续传请求（默认自适应并发与 4 MiB 分片阈值）。
    #[must_use]
    pub fn public_read_only(dest_path: PathBuf) -> Self {
        let concurrency = ResolvedDownloadConcurrency::default();
        Self {
            dest_path,
            expected_sha256: None,
            expected_total_bytes: None,
            version: None,
            options: MirrorRequestOptions::public_read_only(),
            retry_policy: RetryPolicy::default(),
            max_connections: concurrency.max_connections(),
            concurrency,
            global_budget: None,
            min_chunked_bytes: DEFAULT_MIN_CHUNKED_BYTES,
        }
    }

    /// 设置单文件并发连接数（自动钳制至 `1..=MAX_DOWNLOAD_CONNECTIONS` 并同步更新 `concurrency`）。
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        let clamped = max_connections.clamp(1, MAX_DOWNLOAD_CONNECTIONS);
        self.max_connections = clamped;
        self.concurrency = ResolvedDownloadConcurrency::Fixed(clamped as u8);
        self
    }

    /// 设置运行时下载并发策略（同时同步更新 `max_connections`）。
    #[must_use]
    pub fn with_concurrency(mut self, concurrency: ResolvedDownloadConcurrency) -> Self {
        let normalized_max = concurrency.max_connections();
        self.concurrency = match concurrency {
            ResolvedDownloadConcurrency::Fixed(_) => {
                ResolvedDownloadConcurrency::Fixed(normalized_max as u8)
            }
            ResolvedDownloadConcurrency::Adaptive { .. } => ResolvedDownloadConcurrency::Adaptive {
                max_connections: normalized_max as u8,
            },
        };
        self.max_connections = normalized_max;
        self
    }

    /// 绑定跨文件共享的全局并发连接预算控制器。
    #[must_use]
    pub fn with_global_budget(mut self, budget: Arc<GlobalConcurrencyBudget>) -> Self {
        self.global_budget = Some(budget);
        self
    }

    /// 设置触发单文件分片并发下载的最小体积阈值（字节）。
    #[must_use]
    pub const fn with_min_chunked_bytes(mut self, min_chunked_bytes: u64) -> Self {
        self.min_chunked_bytes = min_chunked_bytes;
        self
    }
}

/// 磁盘断点续传下载完成结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDownloadResponse {
    /// 最终落盘文件路径。
    pub dest_path: PathBuf,
    /// 最终文件总字节数。
    pub total_bytes: u64,
    /// 整文件实际 SHA-256（小写十六进制）。
    pub sha256: String,
    /// 最终命中的 HTTP 状态码（复用已校验本地缓存时为 `200`）。
    pub status_code: u16,
    /// 最终实际请求的 URL。
    pub final_url: String,
    /// 最终命中的镜像规则名称（直连原站时为 `None`）。
    pub active_mirror_name: Option<String>,
    /// 本次下载是否从已有 `.part` 断点续传恢复。
    pub resumed_from_part: bool,
    /// 本次下载发生的重试次数。
    pub retry_count: u32,
}

/// 解析后的 HTTP `Content-Range` 响应头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedContentRange {
    /// 字节区间：`bytes <start>-<end>/<total>`（`total` 为 `*` 时为 `None`）。
    Range {
        /// 起始偏移（含）。
        start: u64,
        /// 结束偏移（含）。
        end: u64,
        /// 资源总长度（若服务端提供）。
        total: Option<u64>,
    },
    /// 仅返回总长度（常用于 `416 Range Not Satisfiable`：`bytes */<total>`）。
    Unsatisfied {
        /// 资源总长度。
        total: u64,
    },
}

/// 构造 `<dest>.part` 临时断点文件路径。
#[must_use]
pub fn part_file_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// 构造 `<dest>.part.meta.json` sidecar 元信息路径。
#[must_use]
pub fn part_meta_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part.meta.json");
    PathBuf::from(os)
}

/// 解析 HTTP `Content-Range` 响应头（支持 `bytes start-end/total` 与 `bytes */total`）。
#[must_use]
pub fn parse_content_range(raw: &str) -> Option<ParsedContentRange> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))?;
    let (range_part, total_part) = rest.split_once('/')?;
    let range_part = range_part.trim();
    let total_part = total_part.trim();

    if range_part == "*" {
        let total = total_part.parse::<u64>().ok()?;
        return Some(ParsedContentRange::Unsatisfied { total });
    }

    let (start_str, end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total_part == "*" {
        None
    } else {
        Some(total_part.parse::<u64>().ok()?)
    };
    Some(ParsedContentRange::Range { start, end, total })
}

/// 解析 `Retry-After` 响应头（支持整数秒数与 RFC 9110 IMF-fixdate HTTP-date，不合法时返回 `None`）。
#[must_use]
pub fn parse_retry_after_header(val: &HeaderValue) -> Option<Duration> {
    let raw = val.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let target = parse_http_date(raw)?;
    let now = SystemTime::now();
    Some(target.duration_since(now).unwrap_or(Duration::ZERO))
}

/// 纯 Rust 解析 RFC 9110 IMF-fixdate（例如 `Sun, 06 Nov 1994 08:49:37 GMT`）。
fn parse_http_date(raw: &str) -> Option<SystemTime> {
    // 跳过可选星期前缀 "Sun, "
    let after_day = raw.split_once(',').map_or(raw, |(_, rest)| rest.trim());
    let mut parts = after_day.split_whitespace();
    let day: u64 = parts.next()?.parse().ok()?;
    let month_str = parts.next()?;
    let year: i64 = parts.next()?.parse().ok()?;
    let time_str = parts.next()?;
    let tz = parts.next()?;
    if !tz.eq_ignore_ascii_case("GMT") {
        return None;
    }
    let month: u32 = match month_str.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let mut tparts = time_str.split(':');
    let hour: u64 = tparts.next()?.parse().ok()?;
    let min: u64 = tparts.next()?.parse().ok()?;
    let sec: u64 = tparts.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day as u32);
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    UNIX_EPOCH.checked_add(Duration::from_secs(total_secs))
}

/// Howard Hinnant civil-to-days 算法：返回相对 1970-01-01 的天数。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = u64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// 基于 [`SharedNetworkProfile`] 构造统一出站 `reqwest::blocking::Client` 的工厂与镜像传输执行器。
#[derive(Clone)]
pub struct MirrorHttpClient {
    profile: SharedNetworkProfile,
    user_agent: String,
    proxied_client: Client,
    direct_client: Client,
    /// 分片下载专用 HTTP/1.1 独立连接池（防止 HTTP/2 单 TCP 多路复用退化）。
    chunked_proxied_client: Client,
    /// 分片下载专用直连 HTTP/1.1 独立连接池。
    chunked_direct_client: Client,
    health_tracker: Arc<Mutex<MirrorHealthTracker>>,
    race_cache: Arc<Mutex<MirrorRaceCache>>,
    region_hint_override: Option<LocalRegionHint>,
    system_proxy_active_override: Option<bool>,
    auto_race_enabled: bool,
    low_speed_limit_bps: u64,
    low_speed_window: Duration,
    backoff_sleeper: Option<BackoffSleeper>,
}

impl std::fmt::Debug for MirrorHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorHttpClient")
            .field("profile", &self.profile)
            .field("user_agent", &self.user_agent)
            .field("has_custom_sleeper", &self.backoff_sleeper.is_some())
            .finish_non_exhaustive()
    }
}

impl MirrorHttpClient {
    /// 根据共享网络档案与 User-Agent 构造统一出站传输客户端。
    pub fn new(
        profile: SharedNetworkProfile,
        user_agent: impl Into<String>,
    ) -> UpdaterResult<Self> {
        profile.validate()?;
        let raw_ua = user_agent.into();
        let proxied_client = build_reqwest_client(&profile.proxy, false, &raw_ua)?;
        let direct_client = build_reqwest_client(&profile.proxy, true, &raw_ua)?;
        let chunked_proxied_client = build_reqwest_client_with_pool(
            &profile.proxy,
            false,
            &raw_ua,
            true,
            Some(MAX_DOWNLOAD_CONNECTIONS),
        )?;
        let chunked_direct_client = build_reqwest_client_with_pool(
            &profile.proxy,
            true,
            &raw_ua,
            true,
            Some(MAX_DOWNLOAD_CONNECTIONS),
        )?;
        let ua = sanitize_http_user_agent(&raw_ua);
        Ok(Self {
            profile,
            user_agent: ua,
            proxied_client,
            direct_client,
            chunked_proxied_client,
            chunked_direct_client,
            health_tracker: Arc::new(Mutex::new(MirrorHealthTracker::default())),
            race_cache: Arc::new(Mutex::new(MirrorRaceCache::default())),
            region_hint_override: None,
            system_proxy_active_override: None,
            auto_race_enabled: true,
            low_speed_limit_bps: DEFAULT_LOW_SPEED_LIMIT_BPS,
            low_speed_window: Duration::from_secs(DEFAULT_LOW_SPEED_WINDOW_SECS),
            backoff_sleeper: None,
        })
    }

    /// 注入自定义退避等待钩子（便于离线确定性单测避免真实 `sleep`）。
    #[must_use]
    pub fn with_backoff_sleeper(mut self, sleeper: BackoffSleeper) -> Self {
        self.backoff_sleeper = Some(sleeper);
        self
    }

    /// 注入自定义会话镜像健康度追踪器（便于跨客户端共享或测试自定义熔断阈值）。
    #[must_use]
    pub fn with_health_tracker(mut self, tracker: Arc<Mutex<MirrorHealthTracker>>) -> Self {
        self.health_tracker = tracker;
        self
    }

    /// 注入自定义按需并发竞速缓存（便于在运行时跨检查/下载共享 6 小时测速结果或单测隔离）。
    #[must_use]
    pub fn with_race_cache(mut self, cache: Arc<Mutex<MirrorRaceCache>>) -> Self {
        self.race_cache = cache;
        self
    }

    /// 显式覆写本地区域启发结果（便于离线确定性单测）。
    #[must_use]
    pub const fn with_region_hint(mut self, hint: LocalRegionHint) -> Self {
        self.region_hint_override = Some(hint);
        self
    }

    /// 显式覆写系统代理活跃判定（便于离线确定性单测）。
    #[must_use]
    pub const fn with_system_proxy_active(mut self, active: bool) -> Self {
        self.system_proxy_active_override = Some(active);
        self
    }

    /// 控制下载前是否自动触发按需并发竞速（默认 `true`，对本地回环地址默认跳过以免干扰测试桩）。
    #[must_use]
    pub const fn with_auto_race(mut self, enabled: bool) -> Self {
        self.auto_race_enabled = enabled;
        self
    }

    /// 配置运行时低速熔断阈值与观察窗口（`limit_bps == 0` 或 `window.is_zero()` 表示关闭）。
    #[must_use]
    pub const fn with_low_speed_breaker(mut self, limit_bps: u64, window: Duration) -> Self {
        self.low_speed_limit_bps = limit_bps;
        self.low_speed_window = window;
        self
    }

    /// 获取会话内镜像健康度追踪器句柄。
    #[must_use]
    pub fn health_tracker(&self) -> Arc<Mutex<MirrorHealthTracker>> {
        Arc::clone(&self.health_tracker)
    }

    /// 获取按需并发竞速缓存句柄。
    #[must_use]
    pub fn race_cache(&self) -> Arc<Mutex<MirrorRaceCache>> {
        Arc::clone(&self.race_cache)
    }

    fn effective_region_hint(&self) -> LocalRegionHint {
        self.region_hint_override
            .unwrap_or_else(detect_local_region_hint)
    }

    fn has_active_proxy(&self) -> bool {
        match self.profile.proxy.mode {
            ProxyMode::Direct => false,
            ProxyMode::Manual => !self.profile.proxy.manual.host.trim().is_empty(),
            ProxyMode::Auto => self
                .system_proxy_active_override
                .unwrap_or_else(|| detect_system_proxy().has_any_proxy()),
        }
    }

    /// 导出底层遵循代理配置的 `reqwest::blocking::Client`（供宿主资产下载器复用）。
    #[must_use]
    pub fn raw_proxied_client(&self) -> &Client {
        &self.proxied_client
    }

    /// 导出底层强制直连（绕过代理）的 `reqwest::blocking::Client`。
    #[must_use]
    pub fn raw_direct_client(&self) -> &Client {
        &self.direct_client
    }

    /// 获取当前生效的网络档案引用。
    #[must_use]
    pub fn profile(&self) -> &SharedNetworkProfile {
        &self.profile
    }

    /// 获取当前配置的 User-Agent。
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn sleep_backoff(
        &self,
        delay: Duration,
        cancel_flag: Option<&AtomicBool>,
        pause_flag: Option<&AtomicBool>,
    ) -> UpdaterResult<()> {
        if let Some(ref sleeper) = self.backoff_sleeper {
            sleeper(delay, cancel_flag, pause_flag)
        } else {
            default_interruptible_sleep(delay, cancel_flag, pause_flag)
        }
    }

    fn record_mirror_success(&self, rule_id: Option<&str>) {
        if let Some(rid) = rule_id {
            self.health_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_success(rid);
        }
    }

    fn record_mirror_failure(&self, rule_id: Option<&str>) {
        if let Some(rid) = rule_id {
            self.health_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_failure(rid);
        }
    }

    /// 下载完整字节内容（支持镜像重写、会话健康度降权、302 链防环、认证头剥离、自动回退原站与流式进度回调）。
    pub fn get_bytes(
        &self,
        origin_url: &str,
        options: &MirrorRequestOptions,
        mut on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        let parsed_origin = Url::parse(origin_url).map_err(|err| {
            UpdaterError::InvalidUrl(format!("failed to parse `{origin_url}`: {err}"))
        })?;
        validate_origin_url(&parsed_origin)?;
        self.execute_get(&parsed_origin, options, &mut on_chunk)
    }

    /// 拉取并严格通过 Ed25519 验签的远程内置镜像目录（`mirrors.json`）。
    ///
    /// 目录本身已受 Ed25519 签名校验保护，因此默认启用 `allow_mirror = true` 经镜像池拉取，
    /// 并启用发现级超时预算与 JSON 内容劫持哨兵。
    pub fn fetch_signed_mirror_catalog(
        &self,
        catalog_url: &str,
        verifier: &dyn ManifestSignatureVerifier,
    ) -> UpdaterResult<SignedMirrorCatalog> {
        let opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
        let response = self.get_bytes(catalog_url, &opts, None)?;
        SignedMirrorCatalog::parse_and_verify(&response.bytes, verifier)
    }

    /// 单流 HTTP `Range` 磁盘断点续传下载（写入 `<dest>.part` 与 `<dest>.part.meta.json`）。
    ///
    /// - 若 `dest_path` 已存在且与 `expected_sha256` 一致，直接复用缓存零网络请求；
    /// - 存在 `.part` 时发送 `Range: bytes=<offset>-`，仅同源时附带 `If-Range`，跨镜像切换通过
    ///   `Content-Range` 总长度一致性兜底；
    /// - 完整处理 `206 Partial Content`、`200 OK` 与 `416 Range Not Satisfiable`；
    /// - 单候选遇瞬断 I/O、5xx、429 时执行指数退避重试（含 `Retry-After` 与实时响应暂停/取消），
    ///   耗尽后记录会话失败降权并无缝切换下一镜像或原站续传同一 `.part`；
    /// - 下载完成后强制校验 SHA-256；若来自续传的 `.part` 校验失败，自动删除 `.part` 并干净重下 1 次。
    pub fn download_to_file_resumable(
        &self,
        origin_url: &str,
        req: &ResumableDownloadRequest,
        mut on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<FileDownloadResponse> {
        let parsed_origin = Url::parse(origin_url).map_err(|err| {
            UpdaterError::InvalidUrl(format!("failed to parse `{origin_url}`: {err}"))
        })?;
        validate_origin_url(&parsed_origin)?;

        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();
        check_control_flags(cancel_flag, pause_flag)?;

        if let Some(parent) = req.dest_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let part_path = part_file_path(&req.dest_path);
        let meta_path = part_meta_path(&req.dest_path);
        ensure_not_symlink(&req.dest_path)?;
        ensure_not_symlink(&part_path)?;
        ensure_not_symlink(&meta_path)?;

        // 若目标文件已落盘且哈希与预期完全一致，直接复用已校验缓存
        let dest_is_regular = fs::symlink_metadata(&req.dest_path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file());
        if dest_is_regular
            && let Some(ref expected) = req.expected_sha256
            && let Ok((actual_sha, size)) = compute_file_sha256_and_len(&req.dest_path)
            && actual_sha.eq_ignore_ascii_case(expected.trim())
        {
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            if let Some(cb) = on_chunk.as_mut() {
                cb(size, Some(size), None);
            }
            return Ok(FileDownloadResponse {
                dest_path: req.dest_path.clone(),
                total_bytes: size,
                sha256: actual_sha,
                status_code: 200,
                final_url: origin_url.to_string(),
                active_mirror_name: None,
                resumed_from_part: false,
                retry_count: 0,
            });
        }

        // 若满足按需竞速条件且 6 小时缓存未命中，先做一次并发 64 KiB Range 竞速选出真实最快线路
        self.maybe_auto_race_for_download(&parsed_origin, req.options.allow_mirror);

        let mut total_retries: u32 = 0;

        for clean_round in 0..=1u8 {
            check_control_flags(cancel_flag, pause_flag)?;

            let mut meta = load_compatible_part_meta(&meta_path, &part_path, origin_url, req);
            let initial_part_len = part_file_len(&part_path);
            let has_chunked_resume = !meta.chunks.is_empty() && clean_round == 0;
            let mut resumed_from_part = if has_chunked_resume {
                meta.chunks.iter().any(|c| c.downloaded > 0)
            } else {
                initial_part_len > 0 && clean_round == 0
            };
            if clean_round > 0 {
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&meta_path);
                meta = fresh_part_meta(origin_url, req);
            }

            let effective_connections = req.max_connections.clamp(1, MAX_DOWNLOAD_CONNECTIONS);
            let known_total = meta.total_bytes.or(req.expected_total_bytes);
            let has_single_stream_partial = meta.chunks.is_empty() && initial_part_len > 0;
            let below_min_threshold =
                known_total.is_some_and(|total| total < req.min_chunked_bytes.max(2));
            let try_chunked = clean_round == 0
                && effective_connections > 1
                && !has_single_stream_partial
                && (has_chunked_resume || !below_min_threshold);

            let transfer = if try_chunked {
                match self.try_execute_chunked_round(
                    &parsed_origin,
                    req,
                    effective_connections,
                    &part_path,
                    &meta_path,
                    &mut meta,
                    &mut resumed_from_part,
                    &mut total_retries,
                    &mut on_chunk,
                )? {
                    Some(completed) => completed,
                    None => {
                        // 服务端不支持 Range、体积不足或发生 206->200 / ETag 变更，清理脏状态后无缝回退单流
                        if !meta.chunks.is_empty() || part_path.exists() {
                            meta = fresh_part_meta(origin_url, req);
                            let _ = fs::remove_file(&part_path);
                            let _ = fs::remove_file(&meta_path);
                            resumed_from_part = false;
                        }
                        let _permit = req
                            .global_budget
                            .as_deref()
                            .map(GlobalConcurrencyBudget::acquire_blocking);
                        self.execute_resumable_round(
                            &parsed_origin,
                            req,
                            &part_path,
                            &meta_path,
                            &mut meta,
                            &mut resumed_from_part,
                            &mut total_retries,
                            &mut on_chunk,
                        )?
                    }
                }
            } else {
                let _permit = req
                    .global_budget
                    .as_deref()
                    .map(GlobalConcurrencyBudget::acquire_blocking);
                self.execute_resumable_round(
                    &parsed_origin,
                    req,
                    &part_path,
                    &meta_path,
                    &mut meta,
                    &mut resumed_from_part,
                    &mut total_retries,
                    &mut on_chunk,
                )?
            };

            let (actual_sha, final_len) = compute_file_sha256_and_len(&part_path)?;
            if let Some(ref expected) = req.expected_sha256 {
                let expected_norm = expected.trim().to_ascii_lowercase();
                if actual_sha != expected_norm {
                    let _ = fs::remove_file(&part_path);
                    let _ = fs::remove_file(&meta_path);
                    // 来自续传的 `.part` 哈希不匹配时，自动清理并干净重下 1 次
                    if resumed_from_part && clean_round == 0 {
                        continue;
                    }
                    return Err(UpdaterError::CoreUpdate(UpdateError::ChecksumMismatch {
                        asset: req.dest_path.display().to_string(),
                        expected: expected_norm,
                        actual: actual_sha,
                    }));
                }
            }

            if let Ok(f) = OpenOptions::new().read(true).open(&part_path) {
                let _ = f.sync_all();
            }
            atomic_replace_file(&part_path, &req.dest_path)?;
            let _ = fs::remove_file(&meta_path);
            self.record_mirror_success(transfer.rule_id.as_deref());

            return Ok(FileDownloadResponse {
                dest_path: req.dest_path.clone(),
                total_bytes: final_len,
                sha256: actual_sha,
                status_code: transfer.status_code,
                final_url: transfer.final_url,
                active_mirror_name: transfer.active_mirror_name,
                resumed_from_part,
                retry_count: total_retries,
            });
        }

        Err(UpdaterError::network(
            "resumable download failed after clean redownload",
            None,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_execute_chunked_round(
        &self,
        origin_url: &Url,
        req: &ResumableDownloadRequest,
        connections: usize,
        part_path: &Path,
        meta_path: &Path,
        meta: &mut ResumablePartMeta,
        resumed_from_part: &mut bool,
        total_retries: &mut u32,
        on_chunk: &mut Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<Option<CompletedPartTransfer>> {
        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();
        check_control_flags(cancel_flag, pause_flag)?;

        // 1. 若已有完整且合法的分片断点元信息，优先复用总长；否则发送 1 字节 Range 探测确认服务端支持 206
        let probe = if let Some(total) = meta.total_bytes
            && chunks_cover_total(&meta.chunks, total)
            && part_file_len(part_path) == total
        {
            RangeProbeInfo {
                total_bytes: total,
                final_url: meta
                    .final_url
                    .clone()
                    .or_else(|| meta.last_source_url.clone())
                    .unwrap_or_else(|| origin_url.to_string()),
                rule_id: meta.last_mirror_id.clone(),
                active_mirror_name: None,
                strong_etag: meta
                    .strong_etag
                    .clone()
                    .filter(|v| is_strong_etag(v))
                    .or_else(|| meta.etag.clone().filter(|v| is_strong_etag(v))),
                last_modified: meta.last_modified.clone(),
                bypass_proxy: false,
                mirror_origin: None,
            }
        } else {
            let probe_permit = req
                .global_budget
                .as_deref()
                .map(GlobalConcurrencyBudget::acquire_blocking);
            let probed_res = self.probe_range_support(origin_url, req);
            drop(probe_permit);
            let Some(probed) = probed_res? else {
                return Ok(None);
            };
            if probed.total_bytes < req.min_chunked_bytes.max(2) {
                return Ok(None);
            }
            if let Some(expected_total) = req.expected_total_bytes
                && expected_total != probed.total_bytes
            {
                return Ok(None);
            }
            probed
        };

        let total_bytes = probe.total_bytes;
        if total_bytes > MAX_CHUNKED_DOWNLOAD_BYTES {
            return Err(UpdaterError::InvalidConfig(format!(
                "remote file size {total_bytes} exceeds maximum allowed chunked download limit ({MAX_CHUNKED_DOWNLOAD_BYTES} bytes)"
            )));
        }
        let is_adaptive = req.concurrency.is_adaptive();
        let budget_cap = req.global_budget.as_deref().map_or(
            MAX_DOWNLOAD_CONNECTIONS,
            GlobalConcurrencyBudget::max_connections,
        );
        let total_bytes_usize = usize::try_from(total_bytes).unwrap_or(usize::MAX);
        let max_limit = connections.min(budget_cap).min(total_bytes_usize).max(1);
        if max_limit <= 1 {
            return Ok(None);
        }

        let initial_target = if is_adaptive {
            ADAPTIVE_INITIAL_CONNECTIONS.min(max_limit)
        } else {
            max_limit
        };

        // 2. 初始化或复用分片表与预分配 `.part` 文件（使用 set_len，禁用 glibc posix_fallocate）
        if !chunks_cover_total(&meta.chunks, total_bytes) || part_file_len(part_path) != total_bytes
        {
            meta.chunks = build_equal_chunks(total_bytes, initial_target);
            meta.total_bytes = Some(total_bytes);
            meta.strong_etag = probe.strong_etag.clone();
            meta.etag = probe.strong_etag.clone();
            meta.last_modified = probe.last_modified.clone();
            meta.final_url = Some(probe.final_url.clone());
            meta.last_source_url = Some(probe.final_url.clone());
            meta.last_mirror_id = probe.rule_id.clone();
            *resumed_from_part = false;
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part_path)?;
            file.set_len(total_bytes)?;
            let _ = persist_part_meta(meta_path, meta);
        } else if meta.chunks.iter().any(|c| c.downloaded > 0) {
            *resumed_from_part = true;
        }

        // 若所有分片均已落盘完成，直接交由上层执行终态 SHA-256 校验与原子重命名
        if meta.chunks.iter().all(ResumableChunkMeta::is_complete) {
            if let Some(cb) = on_chunk.as_mut() {
                cb(
                    total_bytes,
                    Some(total_bytes),
                    probe.active_mirror_name.as_deref(),
                );
            }
            return Ok(Some(CompletedPartTransfer {
                status_code: 206,
                final_url: probe.final_url,
                rule_id: probe.rule_id,
                active_mirror_name: probe.active_mirror_name,
            }));
        }

        // 自适应最小可切分阈值：默认 1 MiB；小体积自定义阈值场景自适应下调
        let min_split_size = DEFAULT_MIN_SPLIT_SIZE.min((total_bytes / 4).max(16 * 1024));
        let initial_done: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        let initial_runtime_chunks: Vec<ChunkRuntime> = meta
            .chunks
            .iter()
            .map(|c| ChunkRuntime {
                start: c.start,
                end: c.end,
                downloaded: c.downloaded,
                assigned_worker: None,
                started_at: None,
                last_progress_at: None,
                last_bytes_snapshot: c.downloaded,
                ema_bps: 0.0,
                evictions: 0,
                evicted_generation: 0,
            })
            .collect();

        let shared_state = Arc::new((
            Mutex::new(SchedulerState {
                meta: meta.clone(),
                chunks: initial_runtime_chunks,
                cached_final_url: probe.final_url.clone(),
                strong_etag: probe.strong_etag.clone(),
                bypass_proxy: probe.bypass_proxy,
                mirror_origin: probe.mirror_origin.clone(),
                url_refresh_generation: 0,
                url_refreshed_once: false,
                active_workers: 0,
                next_worker_id: 1,
                congestion_cooldown_until: None,
                congestion_signal: false,
                restart_reason: None,
                all_done: false,
                total_bytes_written: initial_done,
            }),
            Condvar::new(),
        ));

        let total_downloaded = AtomicU64::new(initial_done);
        let retry_acc = AtomicU32::new(0);
        let abort_flag = AtomicBool::new(false);
        let active_threads = AtomicUsize::new(0);
        let target_limit = AtomicUsize::new(initial_target);
        let first_err: Mutex<Option<UpdaterError>> = Mutex::new(None);
        let last_transfer: Mutex<Option<CompletedPartTransfer>> = Mutex::new(None);
        let (progress_tx, progress_rx) = std::sync::mpsc::channel::<(u64, Option<String>)>();

        let mut max_reported = initial_done;

        std::thread::scope(|scope| {
            macro_rules! spawn_worker {
                ($scope:expr, $worker_id:expr, $progress_tx:expr) => {{
                    let shared_ref = &shared_state;
                    let total_downloaded_ref = &total_downloaded;
                    let retry_acc_ref = &retry_acc;
                    let abort_flag_ref = &abort_flag;
                    let active_threads_ref = &active_threads;
                    let target_limit_ref = &target_limit;
                    let first_err_ref = &first_err;
                    let last_transfer_ref = &last_transfer;
                    let worker_id = $worker_id;
                    let worker_tx = $progress_tx.clone();
                    $scope.spawn(move || {
                        let _permit = req
                            .global_budget
                            .as_deref()
                            .map(GlobalConcurrencyBudget::acquire_blocking);
                        active_threads_ref.fetch_add(1, Ordering::AcqRel);
                        let worker_res = self.run_chunk_worker(
                            worker_id,
                            origin_url,
                            req,
                            part_path,
                            meta_path,
                            total_bytes,
                            min_split_size,
                            shared_ref,
                            total_downloaded_ref,
                            retry_acc_ref,
                            abort_flag_ref,
                            target_limit_ref,
                            &worker_tx,
                        );
                        active_threads_ref.fetch_sub(1, Ordering::AcqRel);
                        {
                            let (lock, cvar) = &**shared_ref;
                            let mut guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.active_workers = guard.active_workers.saturating_sub(1);
                            if guard.chunks.iter().all(ChunkRuntime::is_complete) {
                                guard.all_done = true;
                            }
                            cvar.notify_all();
                        }
                        match worker_res {
                            Ok(Some(completed)) => {
                                let mut guard = last_transfer_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                *guard = Some(completed);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                abort_flag_ref.store(true, Ordering::Release);
                                let mut guard = first_err_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if guard.is_none() {
                                    *guard = Some(err);
                                }
                                shared_ref.1.notify_all();
                            }
                        }
                    });
                }};
            }

            // 初始启动探测并发（Adaptive 默认 2，Fixed 为 max_limit）
            for _ in 0..initial_target {
                let worker_id = {
                    let (lock, _) = &*shared_state;
                    let mut guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !has_pending_or_stealable(&guard, min_split_size) {
                        break;
                    }
                    let id = guard.next_worker_id;
                    guard.next_worker_id += 1;
                    guard.active_workers += 1;
                    id
                };
                spawn_worker!(scope, worker_id, &progress_tx);
            }

            // 750ms 自适应控制环 + 进度排空
            let window_dur = Duration::from_millis(ADAPTIVE_WINDOW_MS);
            let mut window_start = Instant::now();
            let mut prev_window_bytes = initial_done;
            let mut prev_bps: f64 = 0.0;
            let mut plateau_streak: u8 = 0;
            let mut plateau_locked = false;

            loop {
                while let Ok((agg, mirror)) = progress_rx.try_recv() {
                    if agg >= max_reported {
                        max_reported = agg;
                        if let Some(cb) = on_chunk.as_mut() {
                            cb(agg, Some(total_bytes), mirror.as_deref());
                        }
                    }
                }

                let (done, active, has_work, congested) = {
                    let (lock, _) = &*shared_state;
                    let mut guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let all_done = guard.chunks.iter().all(ChunkRuntime::is_complete);
                    if all_done {
                        guard.all_done = true;
                    }
                    let cong = guard.congestion_signal;
                    guard.congestion_signal = false;
                    (
                        guard.all_done || abort_flag.load(Ordering::Acquire),
                        guard.active_workers,
                        has_pending_or_stealable(&guard, min_split_size),
                        cong,
                    )
                };

                if done && active == 0 {
                    break;
                }
                if done {
                    let (lock, cvar) = &*shared_state;
                    let guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = cvar.wait_timeout(guard, Duration::from_millis(30));
                    continue;
                }

                // 拥塞信号（429/503/RST）触发 AIMD 乘性减
                if congested {
                    let cur = target_limit.load(Ordering::Acquire);
                    let reduced = (cur / 2).max(1);
                    target_limit.store(reduced, Ordering::Release);
                    plateau_locked = false;
                    plateau_streak = 0;
                }

                // 750ms 窗口评估吞吐梯度与平台期探测
                let elapsed = window_start.elapsed();
                if is_adaptive && elapsed >= window_dur {
                    let cur_bytes = total_downloaded.load(Ordering::Acquire);
                    let delta = cur_bytes.saturating_sub(prev_window_bytes);
                    let cur_bps = delta as f64 / elapsed.as_secs_f64().max(0.001);
                    prev_window_bytes = cur_bytes;
                    window_start = Instant::now();

                    let cur_target = target_limit.load(Ordering::Acquire);
                    if !congested && !plateau_locked && cur_target < max_limit && has_work {
                        if prev_bps <= 0.0 {
                            let next = (cur_target + 1).min(max_limit);
                            target_limit.store(next, Ordering::Release);
                        } else {
                            let gain = (cur_bps - prev_bps) / prev_bps;
                            if gain >= ADAPTIVE_PLATEAU_EPSILON {
                                let next = (cur_target + 1).min(max_limit);
                                target_limit.store(next, Ordering::Release);
                                plateau_streak = 0;
                            } else {
                                plateau_streak = plateau_streak.saturating_add(1);
                                if plateau_streak >= ADAPTIVE_PLATEAU_STREAK {
                                    plateau_locked = true;
                                }
                            }
                        }
                    }
                    prev_bps = cur_bps;
                }

                // 按需扩容或补位（若仍有待处理/可窃取分片且活跃数低于目标）
                let cur_target = target_limit.load(Ordering::Acquire);
                if active < cur_target && has_work && !abort_flag.load(Ordering::Acquire) {
                    let spawn_count = cur_target - active;
                    for _ in 0..spawn_count {
                        let maybe_id = {
                            let (lock, _) = &*shared_state;
                            let mut guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if guard.all_done
                                || abort_flag.load(Ordering::Acquire)
                                || !has_pending_or_stealable(&guard, min_split_size)
                            {
                                None
                            } else {
                                let id = guard.next_worker_id;
                                guard.next_worker_id += 1;
                                guard.active_workers += 1;
                                Some(id)
                            }
                        };
                        if let Some(worker_id) = maybe_id {
                            spawn_worker!(scope, worker_id, &progress_tx);
                        } else {
                            break;
                        }
                    }
                } else if active == 0 && has_work && !abort_flag.load(Ordering::Acquire) {
                    // 安全兜底：只要仍有未完成分片且无活跃 worker，至少拉起 1 个 worker
                    let maybe_id = {
                        let (lock, _) = &*shared_state;
                        let mut guard = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if !guard.all_done {
                            let id = guard.next_worker_id;
                            guard.next_worker_id += 1;
                            guard.active_workers += 1;
                            Some(id)
                        } else {
                            None
                        }
                    };
                    if let Some(worker_id) = maybe_id {
                        spawn_worker!(scope, worker_id, &progress_tx);
                    }
                }

                let wait_slice = Duration::from_millis(50);
                let (lock, cvar) = &*shared_state;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !guard.all_done && !abort_flag.load(Ordering::Acquire) {
                    let _ = cvar.wait_timeout(guard, wait_slice);
                }
            }

            drop(progress_tx);
            while let Ok((agg, mirror)) = progress_rx.recv() {
                if agg >= max_reported {
                    max_reported = agg;
                    if let Some(cb) = on_chunk.as_mut() {
                        cb(agg, Some(total_bytes), mirror.as_deref());
                    }
                }
            }
        });

        *total_retries = total_retries.saturating_add(retry_acc.load(Ordering::Relaxed));
        let final_state = shared_state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut updated_meta = final_state.meta.clone();
        updated_meta.chunks = final_state
            .chunks
            .iter()
            .map(|c| ResumableChunkMeta {
                start: c.start,
                end: c.end,
                downloaded: c.downloaded,
            })
            .collect();
        updated_meta.strong_etag = final_state.strong_etag.clone();
        updated_meta.final_url = Some(final_state.cached_final_url.clone());
        *meta = updated_meta;
        let restart_reason = final_state.restart_reason;
        drop(final_state);

        let _ = persist_part_meta(meta_path, meta);

        // 优先响应取消与暂停控制令牌
        check_control_flags(cancel_flag, pause_flag)?;

        // 若触发 206->200 或 ETag/总长变化，返回 None 交由上层清理脏文件并回退单流重下
        if restart_reason.is_some() {
            return Ok(None);
        }

        if let Some(err) = first_err
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(err);
        }

        let completed = last_transfer
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unwrap_or(CompletedPartTransfer {
                status_code: 206,
                final_url: meta.final_url.clone().unwrap_or(probe.final_url),
                rule_id: probe.rule_id,
                active_mirror_name: probe.active_mirror_name,
            });
        Ok(Some(completed))
    }

    /// 发送轻量 `Range: bytes=0-0` 探针确认服务端是否支持 HTTP 206 分片及远端总长度。
    fn probe_range_support(
        &self,
        origin_url: &Url,
        req: &ResumableDownloadRequest,
    ) -> UpdaterResult<Option<RangeProbeInfo>> {
        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();
        let candidates = self.build_ordered_candidates(origin_url, req.options.allow_mirror);

        for candidate in candidates {
            check_control_flags(cancel_flag, pause_flag)?;
            let mirror_origin = candidate
                .rule_id
                .as_ref()
                .map(|_| candidate.target_url.clone());
            let mut current_url = candidate.target_url.clone();
            let mut current_headers = req.options.headers.clone();
            if candidate.rule_id.is_some() || !is_same_origin(origin_url, &current_url) {
                strip_sensitive_auth_headers(&mut current_headers);
            }
            let mut visited_urls: HashSet<String> = HashSet::new();
            visited_urls.insert(current_url.as_str().to_string());

            let max_hops = req.options.max_redirects.max(1);
            for _hop in 0..=max_hops {
                check_control_flags(cancel_flag, pause_flag)?;
                let mut req_headers = current_headers.clone();
                req_headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

                let effective_bypass =
                    effective_bypass_proxy(&candidate, mirror_origin.as_ref(), &current_url);
                let client = self.select_client(&current_url, effective_bypass);
                let Ok(mut resp) = client
                    .request(Method::GET, current_url.clone())
                    .headers(req_headers)
                    .send()
                else {
                    break;
                };

                let status = resp.status();
                let status_u16 = status.as_u16();
                if status.is_redirection() {
                    let Ok(resolved) = resolve_redirect_url(
                        &current_url,
                        status_u16,
                        resp.headers(),
                        &mut visited_urls,
                    ) else {
                        break;
                    };
                    if !is_same_origin(&current_url, &resolved) {
                        strip_sensitive_auth_headers(&mut current_headers);
                    }
                    current_url = resolved;
                    continue;
                }

                // 若明确声明 Accept-Ranges: none 或 Transfer-Encoding: chunked，直接回退单流
                let accept_ranges_none = resp
                    .headers()
                    .get(ACCEPT_RANGES)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("none"));
                if accept_ranges_none || has_chunked_transfer_encoding(resp.headers()) {
                    return Ok(None);
                }

                if status_u16 == 206 {
                    let parsed = resp
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range);
                    let strong_etag = extract_strong_etag(resp.headers());
                    let last_modified = resp
                        .headers()
                        .get(LAST_MODIFIED)
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    // 排空 1 字节响应体以归还 keep-alive 连接，确保小文件回退单流复用同一 TCP 连接
                    let _ = std::io::copy(&mut resp, &mut std::io::sink());
                    if let Some(ParsedContentRange::Range {
                        start: 0,
                        end: _,
                        total: Some(total),
                    }) = parsed
                    {
                        return Ok(Some(RangeProbeInfo {
                            total_bytes: total,
                            final_url: current_url.to_string(),
                            rule_id: candidate.rule_id.clone(),
                            active_mirror_name: candidate.mirror_name.clone(),
                            strong_etag,
                            last_modified,
                            bypass_proxy: effective_bypass,
                            mirror_origin: mirror_origin.clone(),
                        }));
                    }
                    return Ok(None);
                }

                if status_u16 == 200 {
                    // 服务端明确忽略 Range，直接回退单流
                    return Ok(None);
                }

                // 其他状态码（5xx/404 等）尝试下一候选，或回退由单流统一产出完整诊断错误
                break;
            }
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_chunk_worker(
        &self,
        worker_id: usize,
        origin_url: &Url,
        req: &ResumableDownloadRequest,
        part_path: &Path,
        meta_path: &Path,
        total_bytes: u64,
        min_split_size: u64,
        shared_state: &Arc<(Mutex<SchedulerState>, Condvar)>,
        total_downloaded: &AtomicU64,
        retry_acc: &AtomicU32,
        abort_flag: &AtomicBool,
        target_limit: &AtomicUsize,
        progress_tx: &std::sync::mpsc::Sender<(u64, Option<String>)>,
    ) -> UpdaterResult<Option<CompletedPartTransfer>> {
        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();
        let mut last_completed: Option<CompletedPartTransfer> = None;

        loop {
            check_control_flags(cancel_flag, pause_flag)?;
            if abort_flag.load(Ordering::Acquire) {
                return Ok(last_completed);
            }

            // 缩容自检：若当前活跃线程数超出目标上限，完成当前分片后优雅退出（零强杀）
            let assigned = {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.active_workers > target_limit.load(Ordering::Acquire)
                    && last_completed.is_some()
                {
                    return Ok(last_completed);
                }
                let picked = assign_or_steal_chunk(&mut guard, worker_id, min_split_size);
                if picked.is_none() && guard.chunks.iter().all(ChunkRuntime::is_complete) {
                    guard.all_done = true;
                    cvar.notify_all();
                }
                picked
            };

            let Some((chunk_idx, my_gen)) = assigned else {
                return Ok(last_completed);
            };

            let completed = self.download_assigned_chunk(
                worker_id,
                chunk_idx,
                my_gen,
                origin_url,
                req,
                part_path,
                meta_path,
                total_bytes,
                shared_state,
                total_downloaded,
                retry_acc,
                abort_flag,
                progress_tx,
            )?;
            if let Some(c) = completed {
                last_completed = Some(c);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn download_assigned_chunk(
        &self,
        worker_id: usize,
        chunk_idx: usize,
        my_gen: u64,
        origin_url: &Url,
        req: &ResumableDownloadRequest,
        part_path: &Path,
        meta_path: &Path,
        total_bytes: u64,
        shared_state: &Arc<(Mutex<SchedulerState>, Condvar)>,
        total_downloaded: &AtomicU64,
        retry_acc: &AtomicU32,
        abort_flag: &AtomicBool,
        progress_tx: &std::sync::mpsc::Sender<(u64, Option<String>)>,
    ) -> UpdaterResult<Option<CompletedPartTransfer>> {
        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();
        let max_retries = req.retry_policy.max_retries.max(2);
        let mut attempt: u32 = 0;

        loop {
            check_control_flags(cancel_flag, pause_flag)?;
            if abort_flag.load(Ordering::Acquire) {
                return Ok(None);
            }

            let (
                chunk_start,
                chunk_end,
                chunk_done,
                start_url,
                url_gen,
                expected_strong_etag,
                probe_bypass_proxy,
                mirror_origin,
            ) = {
                let (lock, _) = &**shared_state;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let c = &guard.chunks[chunk_idx];
                if c.assigned_worker != Some(worker_id) || c.evicted_generation != my_gen {
                    return Ok(None);
                }
                if c.is_complete() {
                    return Ok(None);
                }
                (
                    c.start,
                    c.end,
                    c.downloaded,
                    guard.cached_final_url.clone(),
                    guard.url_refresh_generation,
                    guard.strong_etag.clone(),
                    guard.bypass_proxy,
                    guard.mirror_origin.clone(),
                )
            };

            let Ok(parsed_start_url) = Url::parse(&start_url) else {
                let mut guard = shared_state
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::FallbackSingleStream);
                abort_flag.store(true, Ordering::Release);
                shared_state.1.notify_all();
                return Ok(None);
            };

            let range_start = chunk_start.saturating_add(chunk_done);
            let mut current_url = parsed_start_url;
            let mut current_headers = req.options.headers.clone();
            if !is_same_origin(origin_url, &current_url) {
                strip_sensitive_auth_headers(&mut current_headers);
            }
            if let Ok(range_val) =
                HeaderValue::from_str(&format!("bytes={range_start}-{chunk_end}"))
            {
                current_headers.insert(RANGE, range_val);
            }
            if let Some(ref strong) = expected_strong_etag
                && is_strong_etag(strong)
                && let Ok(if_range_val) = HeaderValue::from_str(strong)
            {
                current_headers.insert(IF_RANGE, if_range_val);
            }

            let max_hops = req.options.max_redirects.max(1);
            let mut visited_urls: HashSet<String> = HashSet::new();
            visited_urls.insert(current_url.as_str().to_string());
            let mut send_res = None;
            let mut redirect_failed = false;

            for _hop in 0..=max_hops {
                check_control_flags(cancel_flag, pause_flag)?;
                let effective_bypass = probe_bypass_proxy
                    && mirror_origin
                        .as_ref()
                        .is_some_and(|mo| is_same_origin(mo, &current_url));
                let client = self.select_chunked_client(&current_url, effective_bypass);
                match client
                    .request(Method::GET, current_url.clone())
                    .headers(current_headers.clone())
                    .send()
                {
                    Ok(r) if r.status().is_redirection() => {
                        let status_u16 = r.status().as_u16();
                        let Ok(resolved) = resolve_redirect_url(
                            &current_url,
                            status_u16,
                            r.headers(),
                            &mut visited_urls,
                        ) else {
                            redirect_failed = true;
                            break;
                        };
                        if !is_same_origin(&current_url, &resolved) {
                            strip_sensitive_auth_headers(&mut current_headers);
                        }
                        current_url = resolved;
                    }
                    other => {
                        send_res = Some(other);
                        break;
                    }
                }
            }

            if redirect_failed {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::FallbackSingleStream);
                abort_flag.store(true, Ordering::Release);
                cvar.notify_all();
                return Ok(None);
            }

            let Some(send_res) = send_res else {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::FallbackSingleStream);
                abort_flag.store(true, Ordering::Release);
                cvar.notify_all();
                return Ok(None);
            };

            let mut resp = match send_res {
                Ok(r) => r,
                Err(req_err) => {
                    // 连接重置/瞬断：仅局部重试本分片剩余区间，并通知控制器拥塞信号
                    {
                        let (lock, cvar) = &**shared_state;
                        let mut guard = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.congestion_signal = true;
                        guard.congestion_cooldown_until =
                            Some(Instant::now() + Duration::from_secs(2));
                        cvar.notify_all();
                    }
                    if attempt < max_retries {
                        let prev = retry_acc.fetch_add(1, Ordering::Relaxed);
                        let delay = req.retry_policy.compute_delay(
                            attempt,
                            None,
                            u64::from(prev).wrapping_add(u64::from(worker_id as u32)),
                        );
                        attempt = attempt.saturating_add(1);
                        if let Some(ref counter) = req.options.retry_counter {
                            counter.fetch_add(1, Ordering::Relaxed);
                        }
                        self.sleep_backoff(delay, cancel_flag, pause_flag)?;
                        continue;
                    }
                    return Err(UpdaterError::network(
                        format!(
                            "HTTP chunk request failed: {}",
                            sanitize_reqwest_error(&req_err)
                        ),
                        req_err.status().map(|s| s.as_u16()),
                    ));
                }
            };

            let status = resp.status();
            let status_u16 = status.as_u16();

            // 过期签名 URL（403/401）自动回源 origin_url 重解析一次
            if matches!(status_u16, 401 | 403) {
                let refreshed = self.try_refresh_expired_url(
                    origin_url,
                    req,
                    total_bytes,
                    url_gen,
                    shared_state,
                    abort_flag,
                )?;
                if refreshed {
                    continue;
                }
                return Err(UpdaterError::network(
                    format!("HTTP {status_u16} after signed URL refresh attempt"),
                    Some(status_u16),
                ));
            }

            // 429/503/5xx/408 可重试状态：遵守 Retry-After 或 Full Jitter 退避，并通知 AIMD 乘性减
            if is_retryable_status(status_u16) {
                let retry_after = resp
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(parse_retry_after_header);
                let cooldown = retry_after
                    .unwrap_or_else(|| Duration::from_secs(2))
                    .min(Duration::from_secs(MAX_RETRY_AFTER_SECS));
                {
                    let (lock, cvar) = &**shared_state;
                    let mut guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.congestion_signal = true;
                    guard.congestion_cooldown_until = Some(Instant::now() + cooldown);
                    cvar.notify_all();
                }
                if attempt < max_retries {
                    let prev = retry_acc.fetch_add(1, Ordering::Relaxed);
                    let delay = req.retry_policy.compute_delay(
                        attempt,
                        retry_after,
                        u64::from(prev).wrapping_add(u64::from(worker_id as u32)),
                    );
                    attempt = attempt.saturating_add(1);
                    if let Some(ref counter) = req.options.retry_counter {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    self.sleep_backoff(delay, cancel_flag, pause_flag)?;
                    continue;
                }
                return Err(UpdaterError::network(
                    format!("http status {status_u16} for chunk {chunk_idx}"),
                    Some(status_u16),
                ));
            }

            // 服务端中途从 206 切换为 200 OK：丢弃脏分片回退单流重下
            if status_u16 == 200 {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::FallbackSingleStream);
                abort_flag.store(true, Ordering::Release);
                cvar.notify_all();
                return Ok(None);
            }

            if status_u16 != 206 {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::FallbackSingleStream);
                abort_flag.store(true, Ordering::Release);
                cvar.notify_all();
                return Ok(None);
            }

            let content_range = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);

            let Some(ParsedContentRange::Range {
                start,
                end: _,
                total,
            }) = content_range
            else {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::FallbackSingleStream);
                abort_flag.store(true, Ordering::Release);
                cvar.notify_all();
                return Ok(None);
            };

            let remote_strong_etag = extract_strong_etag(resp.headers());
            let length_mismatch = total.is_some_and(|t| t != total_bytes);
            let etag_mismatch = match (&expected_strong_etag, &remote_strong_etag) {
                (Some(exp), Some(got)) => exp != got,
                _ => false,
            };

            if start != range_start || length_mismatch || etag_mismatch {
                let (lock, cvar) = &**shared_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.restart_reason = Some(ChunkedRestartReason::ValidatorOrLengthChanged);
                abort_flag.store(true, Ordering::Release);
                cvar.notify_all();
                return Ok(None);
            }

            let file = OpenOptions::new().write(true).open(part_path)?;
            let mut buf = [0u8; 32 * 1024];
            let mut local_done = chunk_done;
            let mut since_persist: u64 = 0;
            let mut last_sample_time = Instant::now();
            let mut last_sample_bytes = local_done;

            loop {
                check_control_flags(cancel_flag, pause_flag)?;
                if abort_flag.load(Ordering::Acquire) {
                    return Ok(None);
                }

                // 每次读取前检查最新分片边界与归属权（支持动态窃取截断与慢连接驱逐）
                let (cur_end, still_owner) = {
                    let (lock, _) = &**shared_state;
                    let guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let c = &guard.chunks[chunk_idx];
                    (
                        c.end,
                        c.assigned_worker == Some(worker_id) && c.evicted_generation == my_gen,
                    )
                };
                if !still_owner {
                    return Ok(None);
                }
                let cur_offset = chunk_start.saturating_add(local_done);
                if cur_offset > cur_end {
                    return Ok(Some(CompletedPartTransfer {
                        status_code: 206,
                        final_url: start_url,
                        rule_id: None,
                        active_mirror_name: None,
                    }));
                }

                let remaining = cur_end.saturating_sub(cur_offset).saturating_add(1);
                let to_read = (buf.len() as u64).min(remaining) as usize;
                match resp.read(&mut buf[..to_read]) {
                    Ok(0) => {
                        // 截断 EOF：重新检查最新边界，若未完成则仅局部重试本分片
                        let need_more = {
                            let (lock, _) = &**shared_state;
                            let guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let c = &guard.chunks[chunk_idx];
                            c.assigned_worker == Some(worker_id)
                                && c.evicted_generation == my_gen
                                && chunk_start.saturating_add(local_done) <= c.end
                        };
                        if !need_more {
                            return Ok(Some(CompletedPartTransfer {
                                status_code: 206,
                                final_url: start_url,
                                rule_id: None,
                                active_mirror_name: None,
                            }));
                        }
                        if attempt < max_retries {
                            let prev = retry_acc.fetch_add(1, Ordering::Relaxed);
                            let delay = req.retry_policy.compute_delay(
                                attempt,
                                None,
                                u64::from(prev).wrapping_add(u64::from(worker_id as u32)),
                            );
                            attempt = attempt.saturating_add(1);
                            if let Some(ref counter) = req.options.retry_counter {
                                counter.fetch_add(1, Ordering::Relaxed);
                            }
                            self.sleep_backoff(delay, cancel_flag, pause_flag)?;
                            break;
                        }
                        return Err(UpdaterError::network(
                            format!("chunk {chunk_idx} ended prematurely"),
                            None,
                        ));
                    }
                    Ok(n) => {
                        // 写盘前二次校验最新边界与归属权，防止覆盖已被窃取/驱逐的区间
                        let write_len = {
                            let (lock, _) = &**shared_state;
                            let guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let c = &guard.chunks[chunk_idx];
                            if c.assigned_worker != Some(worker_id)
                                || c.evicted_generation != my_gen
                            {
                                0
                            } else {
                                let write_off = chunk_start.saturating_add(local_done);
                                if write_off > c.end {
                                    0
                                } else {
                                    let allowed = c.end.saturating_sub(write_off).saturating_add(1);
                                    (n as u64).min(allowed) as usize
                                }
                            }
                        };
                        if write_len == 0 {
                            return Ok(Some(CompletedPartTransfer {
                                status_code: 206,
                                final_url: start_url,
                                rule_id: None,
                                active_mirror_name: None,
                            }));
                        }

                        let write_offset = chunk_start.saturating_add(local_done);
                        write_all_at(&file, &buf[..write_len], write_offset)?;

                        let w_u64 = write_len as u64;
                        local_done = local_done.saturating_add(w_u64);
                        since_persist = since_persist.saturating_add(w_u64);
                        let agg = total_downloaded.fetch_add(w_u64, Ordering::Relaxed) + w_u64;

                        let now = Instant::now();
                        let sample_elapsed = now.duration_since(last_sample_time);
                        let update_ema = sample_elapsed >= Duration::from_millis(120);
                        let inst_bps = if update_ema {
                            let db = local_done.saturating_sub(last_sample_bytes);
                            last_sample_time = now;
                            last_sample_bytes = local_done;
                            Some(db as f64 / sample_elapsed.as_secs_f64().max(0.001))
                        } else {
                            None
                        };

                        {
                            let (lock, cvar) = &**shared_state;
                            let mut guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let c = &mut guard.chunks[chunk_idx];
                            if c.assigned_worker == Some(worker_id)
                                && c.evicted_generation == my_gen
                            {
                                c.downloaded = c.downloaded.max(local_done);
                                c.last_progress_at = Some(now);
                                if let Some(bps) = inst_bps {
                                    c.ema_bps = if c.ema_bps <= 0.0 {
                                        bps
                                    } else {
                                        0.3 * bps + 0.7 * c.ema_bps
                                    };
                                }
                            }
                            guard.total_bytes_written = guard.total_bytes_written.max(agg);
                            if since_persist >= CHUNK_META_PERSIST_STEP_BYTES {
                                let mut snapshot = guard.meta.clone();
                                snapshot.chunks = guard
                                    .chunks
                                    .iter()
                                    .map(|cm| ResumableChunkMeta {
                                        start: cm.start,
                                        end: cm.end,
                                        downloaded: cm.downloaded,
                                    })
                                    .collect();
                                let _ = persist_part_meta(meta_path, &snapshot);
                                since_persist = 0;
                            }
                            cvar.notify_one();
                        }
                        let _ = progress_tx.send((agg, None));
                    }
                    Err(io_err) => {
                        {
                            let (lock, cvar) = &**shared_state;
                            let mut guard = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.congestion_signal = true;
                            guard.congestion_cooldown_until =
                                Some(Instant::now() + Duration::from_secs(2));
                            cvar.notify_all();
                        }
                        if attempt < max_retries {
                            let prev = retry_acc.fetch_add(1, Ordering::Relaxed);
                            let delay = req.retry_policy.compute_delay(
                                attempt,
                                None,
                                u64::from(prev).wrapping_add(u64::from(worker_id as u32)),
                            );
                            attempt = attempt.saturating_add(1);
                            if let Some(ref counter) = req.options.retry_counter {
                                counter.fetch_add(1, Ordering::Relaxed);
                            }
                            self.sleep_backoff(delay, cancel_flag, pause_flag)?;
                            break;
                        }
                        return Err(UpdaterError::network(
                            format!("chunk stream read interrupted: {io_err}"),
                            None,
                        ));
                    }
                }
            }
        }
    }

    /// 签名 URL 过期（403/401）时回源 `origin_url` 并发去重重解析一次并校验强 ETag / 总长未变。
    fn try_refresh_expired_url(
        &self,
        origin_url: &Url,
        req: &ResumableDownloadRequest,
        expected_total: u64,
        observed_gen: u64,
        shared_state: &Arc<(Mutex<SchedulerState>, Condvar)>,
        abort_flag: &AtomicBool,
    ) -> UpdaterResult<bool> {
        let should_probe = {
            let (lock, _) = &**shared_state;
            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.url_refresh_generation > observed_gen {
                return Ok(true);
            }
            !guard.url_refreshed_once
        };
        if !should_probe {
            return Ok(false);
        }

        let Some(probed) = self.probe_range_support(origin_url, req)? else {
            return Ok(false);
        };

        let (lock, cvar) = &**shared_state;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if probed.total_bytes != expected_total {
            guard.restart_reason = Some(ChunkedRestartReason::ValidatorOrLengthChanged);
            abort_flag.store(true, Ordering::Release);
            cvar.notify_all();
            return Ok(false);
        }
        if let (Some(prev), Some(next)) = (&guard.strong_etag, &probed.strong_etag)
            && prev != next
        {
            guard.restart_reason = Some(ChunkedRestartReason::ValidatorOrLengthChanged);
            abort_flag.store(true, Ordering::Release);
            cvar.notify_all();
            return Ok(false);
        }
        guard.cached_final_url = probed.final_url.clone();
        guard.bypass_proxy = probed.bypass_proxy;
        guard.mirror_origin = probed.mirror_origin.clone();
        guard.meta.final_url = Some(probed.final_url);
        guard.url_refreshed_once = true;
        guard.url_refresh_generation = guard.url_refresh_generation.saturating_add(1);
        cvar.notify_all();
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_resumable_round(
        &self,
        origin_url: &Url,
        req: &ResumableDownloadRequest,
        part_path: &Path,
        meta_path: &Path,
        meta: &mut ResumablePartMeta,
        resumed_from_part: &mut bool,
        total_retries: &mut u32,
        on_chunk: &mut Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<CompletedPartTransfer> {
        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();

        let candidates = self.build_ordered_candidates(origin_url, req.options.allow_mirror);
        let mut last_err: Option<UpdaterError> = None;
        let mut failure_traces: Vec<String> = Vec::new();

        for candidate in candidates {
            check_control_flags(cancel_flag, pause_flag)?;

            let mut attempt: u32 = 0;
            let mut reset_416_used = false;
            loop {
                check_control_flags(cancel_flag, pause_flag)?;

                let outcome = self.try_candidate_once(
                    origin_url,
                    &candidate,
                    req,
                    part_path,
                    meta_path,
                    meta,
                    resumed_from_part,
                    on_chunk,
                );

                match outcome {
                    Ok(completed) => return Ok(completed),
                    Err(CandidateAttemptError::Control(ctrl_err)) => return Err(*ctrl_err),
                    Err(CandidateAttemptError::Reset416AndRetry) if !reset_416_used => {
                        reset_416_used = true;
                        let _ = fs::remove_file(part_path);
                        let _ = fs::remove_file(meta_path);
                        *meta = fresh_part_meta(origin_url.as_str(), req);
                        *resumed_from_part = false;
                    }
                    Err(CandidateAttemptError::Retryable {
                        err,
                        retry_after,
                        hop,
                        endpoint,
                    }) => {
                        if attempt < req.retry_policy.max_retries {
                            let delay = req.retry_policy.compute_delay(
                                attempt,
                                retry_after,
                                u64::from(*total_retries).wrapping_add(u64::from(attempt)),
                            );
                            attempt = attempt.saturating_add(1);
                            *total_retries = total_retries.saturating_add(1);
                            if let Some(ref counter) = req.options.retry_counter {
                                counter.fetch_add(1, Ordering::Relaxed);
                            }
                            self.sleep_backoff(delay, cancel_flag, pause_flag)?;
                            continue;
                        }
                        let err = *err;
                        self.record_mirror_failure(candidate.rule_id.as_deref());
                        failure_traces.push(format_candidate_failure_trace(
                            &candidate, hop, &endpoint, &err,
                        ));
                        if candidate.allow_fallback {
                            last_err = Some(err);
                            break;
                        }
                        return Err(attach_failure_traces(err, &failure_traces));
                    }
                    Err(CandidateAttemptError::Fatal { err, hop, endpoint }) => {
                        let err = *err;
                        if !err.is_not_found() {
                            self.record_mirror_failure(candidate.rule_id.as_deref());
                        }
                        failure_traces.push(format_candidate_failure_trace(
                            &candidate, hop, &endpoint, &err,
                        ));
                        if candidate.allow_fallback {
                            last_err = Some(err);
                            break;
                        }
                        return Err(attach_failure_traces(err, &failure_traces));
                    }
                    Err(CandidateAttemptError::Reset416AndRetry) => {
                        let endpoint = sanitize_url_for_diag(&candidate.target_url);
                        let err = err_or_416(&endpoint);
                        self.record_mirror_failure(candidate.rule_id.as_deref());
                        failure_traces.push(format_candidate_failure_trace(
                            &candidate, 0, &endpoint, &err,
                        ));
                        if candidate.allow_fallback {
                            last_err = Some(err);
                            break;
                        }
                        return Err(attach_failure_traces(err, &failure_traces));
                    }
                }
            }
        }

        let fallback_err = last_err.unwrap_or_else(|| {
            UpdaterError::network("all mirror candidates and origin download failed", None)
        });
        Err(attach_failure_traces(fallback_err, &failure_traces))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_candidate_once(
        &self,
        origin_url: &Url,
        candidate: &TransportCandidate,
        req: &ResumableDownloadRequest,
        part_path: &Path,
        meta_path: &Path,
        meta: &mut ResumablePartMeta,
        resumed_from_part: &mut bool,
        on_chunk: &mut Option<DownloadChunkCallback<'_>>,
    ) -> Result<CompletedPartTransfer, CandidateAttemptError> {
        let cancel_flag = req.options.cancel_flag.as_deref();
        let pause_flag = req.options.pause_flag.as_deref();

        let mirror_origin = candidate
            .rule_id
            .as_ref()
            .map(|_| candidate.target_url.clone());
        let mut current_url = candidate.target_url.clone();
        let mut current_headers = req.options.headers.clone();
        if candidate.rule_id.is_some() || !is_same_origin(origin_url, &current_url) {
            strip_sensitive_auth_headers(&mut current_headers);
        }

        let mut visited_urls: HashSet<String> = HashSet::new();
        visited_urls.insert(current_url.as_str().to_string());

        let max_hops = req.options.max_redirects.max(1);
        for hop in 0..=max_hops {
            check_control_flags(cancel_flag, pause_flag)
                .map_err(|e| CandidateAttemptError::Control(Box::new(e)))?;

            let current_offset = part_file_len(part_path);
            let mut req_headers = current_headers.clone();
            if current_offset > 0 {
                if let Ok(range_val) = HeaderValue::from_str(&format!("bytes={current_offset}-")) {
                    req_headers.insert(RANGE, range_val);
                }
                // 仅同源且同一候选来源时附带 If-Range，跨镜像切换时不强绑 ETag
                let same_source = meta.last_mirror_id == candidate.rule_id
                    && meta
                        .last_source_url
                        .as_deref()
                        .and_then(|u| Url::parse(u).ok())
                        .is_some_and(|prev| is_same_origin(&prev, &current_url));
                let strong_etag = meta
                    .strong_etag
                    .as_deref()
                    .filter(|v| is_strong_etag(v))
                    .or_else(|| meta.etag.as_deref().filter(|v| is_strong_etag(v)));
                if same_source
                    && let Some(validator) = strong_etag.or(meta.last_modified.as_deref())
                    && let Ok(if_range_val) = HeaderValue::from_str(validator)
                {
                    req_headers.insert(IF_RANGE, if_range_val);
                }
            }

            // bypass_proxy 仅在与镜像首跳同源时生效；跳离镜像域后立即回归全局代理策略
            let effective_bypass =
                effective_bypass_proxy(candidate, mirror_origin.as_ref(), &current_url);
            let client = self.select_client(&current_url, effective_bypass);
            let mut req_builder = client
                .request(Method::GET, current_url.clone())
                .headers(req_headers);
            if let Some(timeout) = req.options.timeout_override {
                req_builder = req_builder.timeout(timeout);
            }
            let send_result = req_builder.send();

            let mut resp = match send_result {
                Ok(resp) => resp,
                Err(req_err) => {
                    let status_code = req_err.status().map(|s| s.as_u16());
                    let err = UpdaterError::network(
                        format!("HTTP request failed: {}", sanitize_reqwest_error(&req_err)),
                        status_code,
                    );
                    return Err(CandidateAttemptError::Retryable {
                        err: Box::new(err),
                        retry_after: None,
                        hop,
                        endpoint: sanitize_url_for_diag(&current_url),
                    });
                }
            };

            let status = resp.status();
            let status_u16 = status.as_u16();
            if status.is_success() && req.options.expected_content != ExpectedContentKind::Any {
                let ct = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                if is_html_content_type(ct.as_deref()) {
                    let err = UpdaterError::suspected_hijack(
                        format!(
                            "unexpected HTML content-type from `{}`",
                            sanitize_url_for_diag(&current_url)
                        ),
                        Some(status_u16),
                        ct,
                    );
                    return Err(CandidateAttemptError::Retryable {
                        err: Box::new(err),
                        retry_after: None,
                        hop,
                        endpoint: sanitize_url_for_diag(&current_url),
                    });
                }
            }

            if status.is_redirection() {
                let resolved = match resolve_redirect_url(
                    &current_url,
                    status_u16,
                    resp.headers(),
                    &mut visited_urls,
                ) {
                    Ok(url) => url,
                    Err(err) => {
                        return Err(CandidateAttemptError::Fatal {
                            err: Box::new(err),
                            hop,
                            endpoint: sanitize_url_for_diag(&current_url),
                        });
                    }
                };
                if !is_same_origin(&current_url, &resolved) {
                    strip_sensitive_auth_headers(&mut current_headers);
                }
                current_url = resolved;
                continue;
            }

            if status_u16 == 416 {
                let remote_total = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                    .and_then(|cr| match cr {
                        ParsedContentRange::Unsatisfied { total } => Some(total),
                        ParsedContentRange::Range { total, .. } => total,
                    });

                // 若已有 `.part` 实际已完整（哈希匹配，或无哈希时与服务端总长一致），直接完成
                if current_offset > 0 {
                    if let Some(ref expected) = req.expected_sha256 {
                        if let Ok((actual_sha, _)) = compute_file_sha256_and_len(part_path)
                            && actual_sha.eq_ignore_ascii_case(expected.trim())
                        {
                            return Ok(CompletedPartTransfer {
                                status_code: 206,
                                final_url: current_url.to_string(),
                                rule_id: candidate.rule_id.clone(),
                                active_mirror_name: candidate.mirror_name.clone(),
                            });
                        }
                    } else if remote_total.is_some_and(|total| total == current_offset) {
                        return Ok(CompletedPartTransfer {
                            status_code: 206,
                            final_url: current_url.to_string(),
                            rule_id: candidate.rule_id.clone(),
                            active_mirror_name: candidate.mirror_name.clone(),
                        });
                    }
                }
                return Err(CandidateAttemptError::Reset416AndRetry);
            }

            if is_retryable_status(status_u16) {
                let retry_after = resp
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(parse_retry_after_header);
                return Err(CandidateAttemptError::Retryable {
                    err: Box::new(UpdaterError::network(
                        format!(
                            "http status {status_u16} from `{}`",
                            sanitize_url_for_diag(&current_url)
                        ),
                        Some(status_u16),
                    )),
                    retry_after,
                    hop,
                    endpoint: sanitize_url_for_diag(&current_url),
                });
            }

            if status_u16 == 206 {
                let content_range = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range);

                let Some(ParsedContentRange::Range {
                    start,
                    end: _,
                    total,
                }) = content_range
                else {
                    return Err(CandidateAttemptError::Fatal {
                        err: Box::new(UpdaterError::network(
                            format!(
                                "HTTP 206 missing valid Content-Range from `{}`",
                                sanitize_url_for_diag(&current_url)
                            ),
                            Some(206),
                        )),
                        hop,
                        endpoint: sanitize_url_for_diag(&current_url),
                    });
                };

                if start != current_offset {
                    return Err(CandidateAttemptError::Fatal {
                        err: Box::new(UpdaterError::network(
                            format!(
                                "HTTP 206 Content-Range start {start} does not match local offset {current_offset}"
                            ),
                            Some(206),
                        )),
                        hop,
                        endpoint: sanitize_url_for_diag(&current_url),
                    });
                }

                // 跨镜像续传核心兜底：校验 Content-Range 总长度与既有元信息/预期长度一致
                let known_total = meta.total_bytes.or(req.expected_total_bytes);
                if let (Some(expected_total), Some(remote_total)) = (known_total, total)
                    && expected_total != remote_total
                {
                    return Err(CandidateAttemptError::Fatal {
                        err: Box::new(UpdaterError::network(
                            format!(
                                "Content-Range total length mismatch: expected {expected_total}, got {remote_total}"
                            ),
                            Some(206),
                        )),
                        hop,
                        endpoint: sanitize_url_for_diag(&current_url),
                    });
                }

                let effective_total = total.or(known_total);
                update_part_meta_from_response(
                    meta,
                    resp.headers(),
                    effective_total,
                    candidate.rule_id.as_deref(),
                    current_url.as_str(),
                );
                let _ = persist_part_meta(meta_path, meta);

                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(part_path)
                    .map_err(|e| CandidateAttemptError::Control(Box::new(UpdaterError::Io(e))))?;

                if current_offset > 0 {
                    *resumed_from_part = true;
                }
                let low_speed_cfg = (candidate.rule_id.is_some()
                    && candidate.allow_fallback
                    && self.low_speed_limit_bps > 0
                    && !self.low_speed_window.is_zero())
                .then_some((self.low_speed_limit_bps, self.low_speed_window));
                stream_response_to_file(
                    &mut resp,
                    &mut file,
                    current_offset,
                    effective_total,
                    candidate.mirror_name.as_deref(),
                    cancel_flag,
                    pause_flag,
                    on_chunk,
                    hop,
                    &current_url,
                    low_speed_cfg,
                )?;

                return Ok(CompletedPartTransfer {
                    status_code: 206,
                    final_url: current_url.to_string(),
                    rule_id: candidate.rule_id.clone(),
                    active_mirror_name: candidate.mirror_name.clone(),
                });
            }

            if status_u16 == 200 {
                let effective_total = resp.content_length().or(req.expected_total_bytes);
                *resumed_from_part = false;
                update_part_meta_from_response(
                    meta,
                    resp.headers(),
                    effective_total,
                    candidate.rule_id.as_deref(),
                    current_url.as_str(),
                );
                let _ = persist_part_meta(meta_path, meta);

                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(part_path)
                    .map_err(|e| CandidateAttemptError::Control(Box::new(UpdaterError::Io(e))))?;

                let low_speed_cfg = (candidate.rule_id.is_some()
                    && candidate.allow_fallback
                    && self.low_speed_limit_bps > 0
                    && !self.low_speed_window.is_zero())
                .then_some((self.low_speed_limit_bps, self.low_speed_window));
                stream_response_to_file(
                    &mut resp,
                    &mut file,
                    0,
                    effective_total,
                    candidate.mirror_name.as_deref(),
                    cancel_flag,
                    pause_flag,
                    on_chunk,
                    hop,
                    &current_url,
                    low_speed_cfg,
                )?;

                return Ok(CompletedPartTransfer {
                    status_code: 200,
                    final_url: current_url.to_string(),
                    rule_id: candidate.rule_id.clone(),
                    active_mirror_name: candidate.mirror_name.clone(),
                });
            }

            return Err(CandidateAttemptError::Fatal {
                err: Box::new(UpdaterError::network(
                    format!(
                        "http status {status_u16} from `{}`",
                        sanitize_url_for_diag(&current_url)
                    ),
                    Some(status_u16),
                )),
                hop,
                endpoint: sanitize_url_for_diag(&current_url),
            });
        }

        Err(CandidateAttemptError::Fatal {
            err: Box::new(UpdaterError::RedirectLoop(format!(
                "exceeded maximum redirect limit ({max_hops})"
            ))),
            hop: max_hops,
            endpoint: sanitize_url_for_diag(&current_url),
        })
    }

    /// 按需并发竞速测速：并发对所有匹配的健康镜像与直连原站发起 64 KiB `Range` 请求，
    /// 同时验证 206 支持、首字节延迟与真实吞吐，并将排序结果写入 6 小时竞速缓存。
    #[must_use]
    pub fn race_candidates_for_url(
        &self,
        origin_url: &Url,
        allow_mirror: bool,
    ) -> Vec<MirrorRaceMeasurement> {
        if !allow_mirror || self.profile.mirror_routing_mode == MirrorRoutingMode::DirectOnly {
            return Vec::new();
        }

        let attempted = HashSet::new();
        let mirror_cands = {
            let tracker = self
                .health_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            build_rewrite_candidates_with_health(
                &self.profile.mirror_rules,
                origin_url,
                &attempted,
                Some(&tracker),
            )
        };
        if mirror_cands.is_empty() {
            return Vec::new();
        }

        let mut pool: Vec<TransportCandidate> =
            select_diverse_race_candidates(&mirror_cands, MAX_RACE_CANDIDATES.saturating_sub(1))
                .into_iter()
                .map(|cand| TransportCandidate {
                    target_url: cand.rewritten_url,
                    rule_id: Some(cand.rule_id),
                    mirror_name: Some(cand.rule_name),
                    bypass_proxy: cand.bypass_proxy,
                    allow_fallback: cand.fallback_to_origin,
                })
                .collect();
        pool.push(TransportCandidate {
            target_url: origin_url.clone(),
            rule_id: None,
            mirror_name: None,
            bypass_proxy: false,
            allow_fallback: false,
        });

        let outcomes = Mutex::new(Vec::with_capacity(pool.len()));
        std::thread::scope(|scope| {
            for cand in &pool {
                let outcomes_ref = &outcomes;
                scope.spawn(move || {
                    let measurement = self.race_single_candidate(origin_url, cand);
                    outcomes_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(measurement);
                });
            }
        });

        let results = outcomes
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = race_bucket_for_url(origin_url);
        self.race_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(bucket, results.clone());
        results
    }

    fn race_single_candidate(
        &self,
        origin_url: &Url,
        candidate: &TransportCandidate,
    ) -> MirrorRaceMeasurement {
        let started = Instant::now();
        let mirror_origin = candidate
            .rule_id
            .as_ref()
            .map(|_| candidate.target_url.clone());
        let mut current_url = candidate.target_url.clone();
        let mut visited_urls: HashSet<String> = HashSet::new();
        visited_urls.insert(current_url.as_str().to_string());
        let range_header = format!("bytes=0-{}", DEFAULT_RACE_PROBE_BYTES.saturating_sub(1));
        let race_timeout = Duration::from_secs(DEFAULT_RACE_TIMEOUT_SECS);

        for _hop in 0..=MAX_PROBE_REDIRECTS {
            let effective_bypass =
                effective_bypass_proxy(candidate, mirror_origin.as_ref(), &current_url);
            let client = self.select_client(&current_url, effective_bypass);
            let mut req_builder = client
                .request(Method::GET, current_url.clone())
                .timeout(race_timeout);
            if let Ok(val) = HeaderValue::from_str(&range_header) {
                req_builder = req_builder.header(RANGE, val);
            }
            let Ok(mut resp) = req_builder.send() else {
                return MirrorRaceMeasurement {
                    rule_id: candidate.rule_id.clone(),
                    reachable: false,
                    ttfb_ms: None,
                    throughput_bps: 0,
                    supports_range: false,
                    status_code: None,
                };
            };

            let status = resp.status();
            let status_u16 = status.as_u16();
            if status.is_redirection() {
                let Ok(resolved) = resolve_redirect_url(
                    &current_url,
                    status_u16,
                    resp.headers(),
                    &mut visited_urls,
                ) else {
                    break;
                };
                current_url = resolved;
                continue;
            }

            let ttfb_ms = started.elapsed().as_millis() as u64;
            if !status.is_success() {
                return MirrorRaceMeasurement {
                    rule_id: candidate.rule_id.clone(),
                    reachable: false,
                    ttfb_ms: Some(ttfb_ms),
                    throughput_bps: 0,
                    supports_range: false,
                    status_code: Some(status_u16),
                };
            }

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok());
            if is_html_content_type(content_type) {
                return MirrorRaceMeasurement {
                    rule_id: candidate.rule_id.clone(),
                    reachable: false,
                    ttfb_ms: Some(ttfb_ms),
                    throughput_bps: 0,
                    supports_range: false,
                    status_code: Some(status_u16),
                };
            }

            let mut bytes_read: u64 = 0;
            let mut buf = [0u8; 16 * 1024];
            let mut first_chunk = true;
            while bytes_read < DEFAULT_RACE_PROBE_BYTES {
                let remaining = (DEFAULT_RACE_PROBE_BYTES - bytes_read) as usize;
                let to_read = buf.len().min(remaining);
                match resp.read(&mut buf[..to_read]) {
                    Ok(0) => break,
                    Ok(n) => {
                        if first_chunk {
                            first_chunk = false;
                            if looks_like_html_prefix(&buf[..n]) {
                                return MirrorRaceMeasurement {
                                    rule_id: candidate.rule_id.clone(),
                                    reachable: false,
                                    ttfb_ms: Some(ttfb_ms),
                                    throughput_bps: 0,
                                    supports_range: false,
                                    status_code: Some(status_u16),
                                };
                            }
                        }
                        bytes_read = bytes_read.saturating_add(n as u64);
                    }
                    Err(_) => {
                        return MirrorRaceMeasurement {
                            rule_id: candidate.rule_id.clone(),
                            reachable: false,
                            ttfb_ms: Some(ttfb_ms),
                            throughput_bps: 0,
                            supports_range: false,
                            status_code: Some(status_u16),
                        };
                    }
                }
            }
            let total_ms = started.elapsed().as_millis().max(1) as u64;
            let throughput_bps = bytes_read.saturating_mul(1000) / total_ms;
            let supports_range = status_u16 == 206;
            let _ = origin_url;
            return MirrorRaceMeasurement {
                rule_id: candidate.rule_id.clone(),
                reachable: true,
                ttfb_ms: Some(ttfb_ms),
                throughput_bps,
                supports_range,
                status_code: Some(status_u16),
            };
        }

        MirrorRaceMeasurement {
            rule_id: candidate.rule_id.clone(),
            reachable: false,
            ttfb_ms: None,
            throughput_bps: 0,
            supports_range: false,
            status_code: None,
        }
    }

    fn maybe_auto_race_for_download(&self, origin_url: &Url, allow_mirror: bool) {
        if !allow_mirror
            || !self.auto_race_enabled
            || self.profile.mirror_routing_mode == MirrorRoutingMode::DirectOnly
        {
            return;
        }
        // 仅对公网 HTTPS 源触发自动按需竞速；明文 HTTP、本地回环及 `.invalid` 测试保留域不触发额外请求
        if !origin_url.scheme().eq_ignore_ascii_case("https")
            || origin_url.host_str().is_some_and(|h| {
                is_loopback_host(h) || h.to_ascii_lowercase().ends_with(".invalid")
            })
        {
            return;
        }
        let bucket = race_bucket_for_url(origin_url);
        let has_fresh = self
            .race_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&bucket)
            .is_some();
        if !has_fresh {
            let _ = self.race_candidates_for_url(origin_url, allow_mirror);
        }
    }

    fn build_ordered_candidates(
        &self,
        origin_url: &Url,
        allow_mirror: bool,
    ) -> Vec<TransportCandidate> {
        let routing_mode = self.profile.mirror_routing_mode;
        if !allow_mirror || routing_mode == MirrorRoutingMode::DirectOnly {
            return vec![TransportCandidate {
                target_url: origin_url.clone(),
                rule_id: None,
                mirror_name: None,
                bypass_proxy: false,
                allow_fallback: false,
            }];
        }

        let attempted = HashSet::new();
        let rewritten = {
            let tracker = self
                .health_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            build_rewrite_candidates_with_health(
                &self.profile.mirror_rules,
                origin_url,
                &attempted,
                Some(&tracker),
            )
        };

        let mut custom_mirrors: Vec<TransportCandidate> = Vec::new();
        let mut builtin_mirrors: Vec<TransportCandidate> = Vec::new();
        for cand in rewritten {
            let tc = TransportCandidate {
                target_url: cand.rewritten_url,
                rule_id: Some(cand.rule_id),
                mirror_name: Some(cand.rule_name),
                bypass_proxy: cand.bypass_proxy,
                allow_fallback: cand.fallback_to_origin,
            };
            if cand.is_builtin {
                builtin_mirrors.push(tc);
            } else {
                custom_mirrors.push(tc);
            }
        }

        // 检查是否存在未过期的按需竞速结果，优先按实测吞吐/延迟排序
        let bucket = race_bucket_for_url(origin_url);
        let cached_race = self
            .race_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&bucket)
            .map(|entry| (entry.ranked_ids.clone(), entry.origin_fast));

        if let Some((ranked_ids, origin_fast)) = cached_race
            && !ranked_ids.is_empty()
        {
            let mut all_pool: Vec<TransportCandidate> = Vec::new();
            all_pool.extend(custom_mirrors);
            all_pool.extend(builtin_mirrors);
            all_pool.push(TransportCandidate {
                target_url: origin_url.clone(),
                rule_id: None,
                mirror_name: None,
                bypass_proxy: false,
                allow_fallback: true,
            });

            let mut ordered: Vec<TransportCandidate> = Vec::with_capacity(all_pool.len());
            for ranked_id in &ranked_ids {
                if routing_mode == MirrorRoutingMode::MirrorFirst
                    && ranked_id.is_none()
                    && !origin_fast
                {
                    continue;
                }
                if let Some(pos) = all_pool.iter().position(|c| &c.rule_id == ranked_id) {
                    ordered.push(all_pool.remove(pos));
                }
            }
            // 将未参与竞速或降权候选按既有优先级追加在后，直连原站兜底
            ordered.extend(all_pool);
            // 最后一个候选不可继续回退
            if let Some(last) = ordered.last_mut()
                && last.rule_id.is_none()
            {
                last.allow_fallback = false;
            }
            return ordered;
        }

        // 无竞速缓存时：在 Auto 模式下依据代理活跃度与本地零隐私区域启发决定内置镜像与原站先后；
        // 用户显式配置的自定义镜像始终保留在原站之前
        let origin_first_for_builtins = match routing_mode {
            MirrorRoutingMode::MirrorFirst => false,
            MirrorRoutingMode::DirectOnly => true,
            MirrorRoutingMode::Auto => {
                self.has_active_proxy() || self.effective_region_hint() == LocalRegionHint::Global
            }
        };

        let mut candidates = Vec::with_capacity(custom_mirrors.len() + builtin_mirrors.len() + 1);
        candidates.extend(custom_mirrors);
        if origin_first_for_builtins {
            candidates.push(TransportCandidate {
                target_url: origin_url.clone(),
                rule_id: None,
                mirror_name: None,
                bypass_proxy: false,
                allow_fallback: !builtin_mirrors.is_empty(),
            });
            candidates.extend(builtin_mirrors);
        } else {
            candidates.extend(builtin_mirrors);
            candidates.push(TransportCandidate {
                target_url: origin_url.clone(),
                rule_id: None,
                mirror_name: None,
                bypass_proxy: false,
                allow_fallback: false,
            });
        }
        candidates
    }

    fn select_client(&self, target_url: &Url, bypass_proxy: bool) -> &Client {
        if bypass_proxy || self.profile.proxy.should_bypass_proxy(target_url) {
            &self.direct_client
        } else {
            &self.proxied_client
        }
    }

    fn select_chunked_client(&self, target_url: &Url, bypass_proxy: bool) -> &Client {
        if bypass_proxy || self.profile.proxy.should_bypass_proxy(target_url) {
            &self.chunked_direct_client
        } else {
            &self.chunked_proxied_client
        }
    }

    /// 统一 GET 请求执行器：采用与断点续传对称的“外层有序候选队列 + 内层单候选重定向链”模型；
    /// 当开启 `race_candidates` 且存在多个候选时，分波并发竞速镜像与原站，首个成功响应立即胜出。
    fn execute_get(
        &self,
        origin_url: &Url,
        options: &MirrorRequestOptions,
        on_chunk: &mut Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        let candidates = self.build_ordered_candidates(origin_url, options.allow_mirror);
        if options.race_candidates && candidates.len() > 1 && on_chunk.is_none() {
            return self.execute_get_raced(origin_url, options, candidates);
        }
        let mut last_err: Option<UpdaterError> = None;
        let mut failure_traces: Vec<String> = Vec::new();

        for candidate in candidates {
            check_control_flags(
                options.cancel_flag.as_deref(),
                options.pause_flag.as_deref(),
            )?;

            match self.try_get_candidate_once(origin_url, &candidate, options, on_chunk) {
                Ok(resp) => {
                    self.record_mirror_success(candidate.rule_id.as_deref());
                    return Ok(resp);
                }
                Err(GetCandidateError::Control(ctrl_err)) => return Err(*ctrl_err),
                Err(GetCandidateError::Failed { err, hop, endpoint }) => {
                    let err = *err;
                    // HTTP 404 属于远端资源尚未就绪，绝不惩罚健康镜像节点
                    if !err.is_not_found() {
                        self.record_mirror_failure(candidate.rule_id.as_deref());
                    }
                    failure_traces.push(format_candidate_failure_trace(
                        &candidate, hop, &endpoint, &err,
                    ));
                    if candidate.allow_fallback {
                        last_err = Some(err);
                        continue;
                    }
                    return Err(attach_failure_traces(err, &failure_traces));
                }
            }
        }

        let fallback_err = last_err.unwrap_or_else(|| {
            UpdaterError::network("all mirror candidates and origin request failed", None)
        });
        Err(attach_failure_traces(fallback_err, &failure_traces))
    }

    /// 面向发现与轻量元数据请求的并发候选竞速执行器：
    /// 首波同时纳入最高优先级候选与直连原站（最多 `MAX_DISCOVERY_RACE_CONCURRENCY` 路），
    /// 任一候选返回合法响应立即胜出并取消同波其余慢源，全部失败后再进入下一波直至穷尽。
    fn execute_get_raced(
        &self,
        origin_url: &Url,
        options: &MirrorRequestOptions,
        all_candidates: Vec<TransportCandidate>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        // 严格遵守 `allow_fallback == false` 截断语义
        let mut eligible = Vec::with_capacity(all_candidates.len());
        for cand in all_candidates {
            let stop_after = !cand.allow_fallback;
            eligible.push(cand);
            if stop_after {
                break;
            }
        }
        if eligible.len() <= 1 {
            let mut no_chunk = None;
            let mut single_opts = options.clone();
            single_opts.race_candidates = false;
            return self.execute_get(origin_url, &single_opts, &mut no_chunk);
        }

        // 重排为波次友好顺序：首波必含首选候选与直连原站（若在列表中），实现镜像与官网同场竞速
        let mut ordered_for_waves: Vec<TransportCandidate> = Vec::with_capacity(eligible.len());
        let mut used = vec![false; eligible.len()];
        ordered_for_waves.push(eligible[0].clone());
        used[0] = true;
        if let Some(origin_idx) = eligible
            .iter()
            .enumerate()
            .position(|(idx, cand)| !used[idx] && cand.rule_id.is_none())
        {
            ordered_for_waves.push(eligible[origin_idx].clone());
            used[origin_idx] = true;
        }
        for (idx, cand) in eligible.into_iter().enumerate() {
            if !used[idx] {
                ordered_for_waves.push(cand);
            }
        }

        let mut last_err: Option<UpdaterError> = None;
        let mut failure_traces: Vec<String> = Vec::new();
        let poll_interval = Duration::from_millis(50);

        for wave in ordered_for_waves.chunks(MAX_DISCOVERY_RACE_CONCURRENCY) {
            check_control_flags(
                options.cancel_flag.as_deref(),
                options.pause_flag.as_deref(),
            )?;

            let wave_cancel = Arc::new(AtomicBool::new(false));
            let (tx, rx) = std::sync::mpsc::channel::<(
                usize,
                Result<HttpDownloadResponse, GetCandidateError>,
            )>();

            for (idx, cand) in wave.iter().enumerate() {
                let tx_clone = tx.clone();
                let client_clone = self.clone();
                let origin_clone = origin_url.clone();
                let cand_clone = cand.clone();
                let mut opts_clone = options.clone();
                opts_clone.cancel_flag = Some(Arc::clone(&wave_cancel));
                let external_cancel = options.cancel_flag.clone();
                let external_pause = options.pause_flag.clone();
                let wave_cancel_clone = Arc::clone(&wave_cancel);

                // 使用 detached 线程并发探测，避免某个挂起候选阻塞已胜出的响应返回
                std::thread::spawn(move || {
                    if wave_cancel_clone.load(Ordering::Relaxed) {
                        let _ = tx_clone.send((
                            idx,
                            Err(GetCandidateError::Control(Box::new(
                                UpdaterError::Cancelled,
                            ))),
                        ));
                        return;
                    }
                    if let Err(ctrl) =
                        check_control_flags(external_cancel.as_deref(), external_pause.as_deref())
                    {
                        let _ =
                            tx_clone.send((idx, Err(GetCandidateError::Control(Box::new(ctrl)))));
                        return;
                    }
                    let mut no_chunk = None;
                    let outcome = client_clone.try_get_candidate_once(
                        &origin_clone,
                        &cand_clone,
                        &opts_clone,
                        &mut no_chunk,
                    );
                    let _ = tx_clone.send((idx, outcome));
                });
            }
            drop(tx);

            let mut received = 0usize;
            while received < wave.len() {
                if let Err(ctrl) = check_control_flags(
                    options.cancel_flag.as_deref(),
                    options.pause_flag.as_deref(),
                ) {
                    wave_cancel.store(true, Ordering::Release);
                    return Err(ctrl);
                }

                let recv_res = if options.cancel_flag.is_some() || options.pause_flag.is_some() {
                    rx.recv_timeout(poll_interval)
                } else {
                    rx.recv()
                        .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
                };

                match recv_res {
                    Ok((idx, Ok(resp))) => {
                        wave_cancel.store(true, Ordering::Release);
                        self.record_mirror_success(wave[idx].rule_id.as_deref());
                        return Ok(resp);
                    }
                    Ok((_, Err(GetCandidateError::Control(ctrl_err)))) => {
                        received += 1;
                        if check_control_flags(
                            options.cancel_flag.as_deref(),
                            options.pause_flag.as_deref(),
                        )
                        .is_err()
                        {
                            wave_cancel.store(true, Ordering::Release);
                            return Err(*ctrl_err);
                        }
                    }
                    Ok((idx, Err(GetCandidateError::Failed { err, hop, endpoint }))) => {
                        received += 1;
                        let err = *err;
                        if !err.is_not_found() {
                            self.record_mirror_failure(wave[idx].rule_id.as_deref());
                        }
                        failure_traces.push(format_candidate_failure_trace(
                            &wave[idx], hop, &endpoint, &err,
                        ));
                        last_err = Some(err);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            wave_cancel.store(true, Ordering::Release);
        }

        let fallback_err = last_err.unwrap_or_else(|| {
            UpdaterError::network("all mirror candidates and origin request failed", None)
        });
        Err(attach_failure_traces(fallback_err, &failure_traces))
    }

    fn try_get_candidate_once(
        &self,
        origin_url: &Url,
        candidate: &TransportCandidate,
        options: &MirrorRequestOptions,
        on_chunk: &mut Option<DownloadChunkCallback<'_>>,
    ) -> Result<HttpDownloadResponse, GetCandidateError> {
        let mirror_origin = candidate
            .rule_id
            .as_ref()
            .map(|_| candidate.target_url.clone());
        let mut current_url = candidate.target_url.clone();
        let mut current_headers = options.headers.clone();
        if candidate.rule_id.is_some() || !is_same_origin(origin_url, &current_url) {
            strip_sensitive_auth_headers(&mut current_headers);
        }

        let mut visited_urls: HashSet<String> = HashSet::new();
        visited_urls.insert(current_url.as_str().to_string());

        let max_hops = options.max_redirects.max(1);
        for hop in 0..=max_hops {
            check_control_flags(
                options.cancel_flag.as_deref(),
                options.pause_flag.as_deref(),
            )
            .map_err(|e| GetCandidateError::Control(Box::new(e)))?;

            // bypass_proxy 仅在与镜像首跳同源时生效；跨源跳转后立即回归全局代理策略
            let effective_bypass =
                effective_bypass_proxy(candidate, mirror_origin.as_ref(), &current_url);
            let client = self.select_client(&current_url, effective_bypass);
            let mut req_builder = client
                .request(Method::GET, current_url.clone())
                .headers(current_headers.clone());
            if let Some(timeout) = options.timeout_override {
                req_builder = req_builder.timeout(timeout);
            }
            let send_result = req_builder.send();

            let mut resp = match send_result {
                Ok(resp) => resp,
                Err(req_err) => {
                    let err = UpdaterError::network(
                        format!("HTTP request failed: {}", sanitize_reqwest_error(&req_err)),
                        req_err.status().map(|s| s.as_u16()),
                    );
                    return Err(GetCandidateError::Failed {
                        err: Box::new(err),
                        hop,
                        endpoint: sanitize_url_for_diag(&current_url),
                    });
                }
            };

            let status = resp.status();
            let status_u16 = status.as_u16();
            let response_etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let response_content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            // HTTP 304 Not Modified 属于 3xx，必须在通用重定向分支前拦截并返回
            if status_u16 == 304 {
                return Ok(HttpDownloadResponse {
                    bytes: Vec::new(),
                    status_code: 304,
                    final_url: current_url.to_string(),
                    active_mirror_name: candidate.mirror_name.clone(),
                    etag: response_etag,
                });
            }

            if status.is_redirection() {
                let resolved = match resolve_redirect_url(
                    &current_url,
                    status_u16,
                    resp.headers(),
                    &mut visited_urls,
                ) {
                    Ok(url) => url,
                    Err(err) => {
                        return Err(GetCandidateError::Failed {
                            err: Box::new(err),
                            hop,
                            endpoint: sanitize_url_for_diag(&current_url),
                        });
                    }
                };
                if !is_same_origin(&current_url, &resolved) {
                    strip_sensitive_auth_headers(&mut current_headers);
                }
                current_url = resolved;
                continue;
            }

            if !status.is_success() {
                let rate_limit_exhausted = status_u16 == 429
                    || (status_u16 == 403
                        && resp
                            .headers()
                            .get("x-ratelimit-remaining")
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.trim() == "0"));
                let err = if rate_limit_exhausted {
                    UpdaterError::rate_limited(
                        format!(
                            "http status {status_u16} from `{}`",
                            sanitize_url_for_diag(&current_url)
                        ),
                        status_u16,
                    )
                } else {
                    UpdaterError::http_status(
                        format!(
                            "http status {status_u16} from `{}`",
                            sanitize_url_for_diag(&current_url)
                        ),
                        status_u16,
                    )
                };
                return Err(GetCandidateError::Failed {
                    err: Box::new(err),
                    hop,
                    endpoint: sanitize_url_for_diag(&current_url),
                });
            }

            // 若响应头已暴露 HTML / XHTML，直接判为疑似劫持并跳过正文缓冲以快速切源
            if options.expected_content != ExpectedContentKind::Any
                && is_html_content_type(response_content_type.as_deref())
            {
                let reason = format!(
                    "unexpected HTML content-type `{}` from `{}`",
                    response_content_type.as_deref().unwrap_or("text/html"),
                    sanitize_url_for_diag(&current_url)
                );
                return Err(GetCandidateError::Failed {
                    err: Box::new(UpdaterError::suspected_hijack(
                        reason,
                        Some(status_u16),
                        response_content_type,
                    )),
                    hop,
                    endpoint: sanitize_url_for_diag(&current_url),
                });
            }

            let total = resp.content_length();
            let mut body = Vec::with_capacity(total.unwrap_or(0).min(16 * 1024 * 1024) as usize);
            let mut buf = [0u8; 32 * 1024];
            let mut downloaded: u64 = 0;

            loop {
                check_control_flags(
                    options.cancel_flag.as_deref(),
                    options.pause_flag.as_deref(),
                )
                .map_err(|e| GetCandidateError::Control(Box::new(e)))?;
                match resp.read(&mut buf) {
                    Ok(0) => {
                        if let Some(reason) = detect_suspected_hijack(
                            options.expected_content,
                            response_content_type.as_deref(),
                            &body,
                        ) {
                            return Err(GetCandidateError::Failed {
                                err: Box::new(UpdaterError::suspected_hijack(
                                    reason,
                                    Some(status_u16),
                                    response_content_type,
                                )),
                                hop,
                                endpoint: sanitize_url_for_diag(&current_url),
                            });
                        }
                        return Ok(HttpDownloadResponse {
                            bytes: body,
                            status_code: status_u16,
                            final_url: current_url.to_string(),
                            active_mirror_name: candidate.mirror_name.clone(),
                            etag: response_etag,
                        });
                    }
                    Ok(n) => {
                        let max_body_bytes =
                            if options.expected_content == ExpectedContentKind::Json {
                                MAX_IN_MEMORY_JSON_RESPONSE_BYTES
                            } else {
                                MAX_IN_MEMORY_RESPONSE_BYTES
                            };
                        let next_downloaded = downloaded.saturating_add(n as u64);
                        if next_downloaded > max_body_bytes as u64 {
                            return Err(GetCandidateError::Failed {
                                err: Box::new(UpdaterError::network(
                                    format!(
                                        "response body exceeded maximum allowed in-memory size ({max_body_bytes} bytes)"
                                    ),
                                    Some(status_u16),
                                )),
                                hop,
                                endpoint: sanitize_url_for_diag(&current_url),
                            });
                        }
                        body.extend_from_slice(&buf[..n]);
                        downloaded = next_downloaded;
                        if let Some(cb) = on_chunk.as_mut() {
                            cb(downloaded, total, candidate.mirror_name.as_deref());
                        }
                    }
                    Err(io_err) => {
                        return Err(GetCandidateError::Failed {
                            err: Box::new(UpdaterError::network(
                                format!("stream read interrupted: {io_err}"),
                                None,
                            )),
                            hop,
                            endpoint: sanitize_url_for_diag(&current_url),
                        });
                    }
                }
            }
        }

        Err(GetCandidateError::Failed {
            err: Box::new(UpdaterError::RedirectLoop(format!(
                "exceeded maximum redirect limit ({max_hops})"
            ))),
            hop: max_hops,
            endpoint: sanitize_url_for_diag(&current_url),
        })
    }

    /// 手动只读探针测速单条镜像规则（`HEAD` 回退 `Range: bytes=0-0` `GET`，对 3xx 跟随最多 3 跳）。
    ///
    /// 当显式传入 `probe_origin_url`（例如尚未发版仓库的清单地址）且探测返回 `HTTP 404` 失败时，
    /// 若规则具备不同的 `default_probe_origin_url()`，会自动回退探测一次该默认只读探针。
    ///
    /// 严禁由后台定时器自动调用；仅响应用户主动测速动作。
    #[must_use]
    pub fn probe_mirror_rule(
        &self,
        rule: &UrlMirrorRule,
        probe_origin_url: Option<&str>,
    ) -> MirrorProbeResult {
        let explicit_origin = probe_origin_url.and_then(|raw| Url::parse(raw).ok());
        let origin_url = explicit_origin
            .clone()
            .or_else(|| rule.default_probe_origin_url());

        let Some(origin) = origin_url else {
            return MirrorProbeResult {
                rule_id: rule.id.clone(),
                probed_url: String::new(),
                reachable: false,
                latency_ms: None,
                status_code: None,
                method_used: "HEAD",
                band: MirrorLatencyBand::SlowOrFailed,
                error: Some(String::from("no valid probe origin URL available")),
            };
        };

        let result = self.probe_mirror_origin(rule, &origin);
        if explicit_origin.is_some()
            && !result.reachable
            && result.status_code == Some(404)
            && let Some(fallback_origin) = rule.default_probe_origin_url()
            && fallback_origin != origin
        {
            return self.probe_mirror_origin(rule, &fallback_origin);
        }
        result
    }

    fn probe_mirror_origin(&self, rule: &UrlMirrorRule, origin: &Url) -> MirrorProbeResult {
        let Some(probed_url) = rule.rewrite_url(origin) else {
            return MirrorProbeResult {
                rule_id: rule.id.clone(),
                probed_url: origin.to_string(),
                reachable: false,
                latency_ms: None,
                status_code: None,
                method_used: "HEAD",
                band: MirrorLatencyBand::SlowOrFailed,
                error: Some(String::from(
                    "mirror target is empty or invalid for rewriting",
                )),
            };
        };

        match self.probe_chain(rule, &probed_url, Method::HEAD, "HEAD") {
            ProbeChainOutcome::Finished(result) => result,
            ProbeChainOutcome::FallbackToRangeGet => {
                match self.probe_chain(rule, &probed_url, Method::GET, "GET(Range)") {
                    ProbeChainOutcome::Finished(result) => result,
                    ProbeChainOutcome::FallbackToRangeGet => MirrorProbeResult {
                        rule_id: rule.id.clone(),
                        probed_url: probed_url.to_string(),
                        reachable: false,
                        latency_ms: None,
                        status_code: None,
                        method_used: "GET(Range)",
                        band: MirrorLatencyBand::SlowOrFailed,
                        error: Some(String::from("probe fallback failed unexpectedly")),
                    },
                }
            }
        }
    }

    fn probe_chain(
        &self,
        rule: &UrlMirrorRule,
        start_url: &Url,
        method: Method,
        method_used: &'static str,
    ) -> ProbeChainOutcome {
        let started = Instant::now();
        let mut current_url = start_url.clone();
        let mut visited_urls: HashSet<String> = HashSet::new();
        visited_urls.insert(current_url.as_str().to_string());

        for _hop in 0..=MAX_PROBE_REDIRECTS {
            let effective_bypass = rule.bypass_proxy && is_same_origin(start_url, &current_url);
            let client = self.select_client(&current_url, effective_bypass);
            let mut req_builder = client.request(method.clone(), current_url.clone());
            if method == Method::GET {
                req_builder = req_builder.header(RANGE, HeaderValue::from_static("bytes=0-0"));
            }

            let resp = match req_builder.send() {
                Ok(resp) => resp,
                Err(err) => {
                    return ProbeChainOutcome::Finished(MirrorProbeResult {
                        rule_id: rule.id.clone(),
                        probed_url: start_url.to_string(),
                        reachable: false,
                        latency_ms: None,
                        status_code: err.status().map(|s| s.as_u16()),
                        method_used,
                        band: MirrorLatencyBand::SlowOrFailed,
                        error: Some(sanitize_reqwest_error(&err)),
                    });
                }
            };

            let status = resp.status();
            let status_u16 = status.as_u16();
            // 若远端不支持 HEAD（400/403/405/501），回退至轻量 Range: bytes=0-0 GET
            if method == Method::HEAD && matches!(status_u16, 400 | 403 | 405 | 501) {
                return ProbeChainOutcome::FallbackToRangeGet;
            }

            if status.is_redirection() {
                match resolve_redirect_url(
                    &current_url,
                    status_u16,
                    resp.headers(),
                    &mut visited_urls,
                ) {
                    Ok(next_url) => {
                        current_url = next_url;
                        continue;
                    }
                    Err(err) => {
                        return ProbeChainOutcome::Finished(MirrorProbeResult {
                            rule_id: rule.id.clone(),
                            probed_url: start_url.to_string(),
                            reachable: false,
                            latency_ms: None,
                            status_code: Some(status_u16),
                            method_used,
                            band: MirrorLatencyBand::SlowOrFailed,
                            error: Some(err.to_string()),
                        });
                    }
                }
            }

            let elapsed_ms = started.elapsed().as_millis() as u64;
            let ok = status.is_success();
            let latency = ok.then_some(elapsed_ms);
            return ProbeChainOutcome::Finished(MirrorProbeResult {
                rule_id: rule.id.clone(),
                probed_url: start_url.to_string(),
                reachable: ok,
                latency_ms: latency,
                status_code: Some(status_u16),
                method_used,
                band: MirrorLatencyBand::from_latency(latency),
                error: if ok {
                    None
                } else {
                    Some(format!("HTTP {status}"))
                },
            });
        }

        ProbeChainOutcome::Finished(MirrorProbeResult {
            rule_id: rule.id.clone(),
            probed_url: start_url.to_string(),
            reachable: false,
            latency_ms: None,
            status_code: None,
            method_used,
            band: MirrorLatencyBand::SlowOrFailed,
            error: Some(format!(
                "exceeded maximum probe redirect limit ({MAX_PROBE_REDIRECTS})"
            )),
        })
    }

    /// 整体分层连通性自检：当显式目标地址（如清单 URL）返回 `HTTP 404` 时，
    /// 自动回退探测 [`DEFAULT_GITHUB_PROBE_ORIGIN_URL`]，区分
    /// 「网络与镜像节点可达但目标清单 404」与「网络/TLS 不可达」。
    #[must_use]
    pub fn check_connectivity(
        &self,
        target_url: &str,
        options: &MirrorRequestOptions,
    ) -> ConnectivityCheckResult {
        self.check_connectivity_with_fallback(target_url, DEFAULT_GITHUB_PROBE_ORIGIN_URL, options)
    }

    /// 带显式回退探针 URL 的分层连通性自检（供自定义仓库或本地 mock 测试复用）。
    #[must_use]
    pub fn check_connectivity_with_fallback(
        &self,
        target_url: &str,
        fallback_probe_url: &str,
        options: &MirrorRequestOptions,
    ) -> ConnectivityCheckResult {
        let mut checked_options = options.clone();
        if checked_options.expected_content == ExpectedContentKind::Any {
            checked_options.expected_content = ExpectedContentKind::Binary;
        }
        let primary_started = Instant::now();
        match self.get_bytes(target_url, &checked_options, None) {
            Ok(resp) => {
                let latency_ms = primary_started.elapsed().as_millis() as u64;
                let mirror_probe = ConnectivityLayerProbe {
                    url: target_url.to_string(),
                    reachable: true,
                    latency_ms: Some(latency_ms),
                    status_code: Some(resp.status_code),
                    active_mirror_name: resp.active_mirror_name.clone(),
                    error: None,
                    suspected_hijack: false,
                };
                ConnectivityCheckResult {
                    status: ConnectivityCheckStatus::Reachable,
                    latency_ms: Some(latency_ms),
                    primary_url: target_url.to_string(),
                    primary_status_code: Some(resp.status_code),
                    primary_error: None,
                    fallback_url: None,
                    fallback_status_code: None,
                    fallback_error: None,
                    active_mirror_name: resp.active_mirror_name,
                    final_url: Some(resp.final_url),
                    api_probe: None,
                    mirror_probe: Some(mirror_probe),
                    custom_discovery_probe: None,
                }
            }
            Err(primary_err) => {
                let fallback_trimmed = fallback_probe_url.trim();
                let should_fallback = primary_err.is_not_found()
                    && !fallback_trimmed.is_empty()
                    && !urls_equivalent(target_url, fallback_trimmed);
                if should_fallback {
                    let fallback_started = Instant::now();
                    return match self.get_bytes(fallback_trimmed, &checked_options, None) {
                        Ok(fb_resp) => {
                            let latency_ms = fallback_started.elapsed().as_millis() as u64;
                            let mirror_probe = ConnectivityLayerProbe {
                                url: fallback_trimmed.to_string(),
                                reachable: true,
                                latency_ms: Some(latency_ms),
                                status_code: Some(fb_resp.status_code),
                                active_mirror_name: fb_resp.active_mirror_name.clone(),
                                error: None,
                                suspected_hijack: false,
                            };
                            ConnectivityCheckResult {
                                status: ConnectivityCheckStatus::NetworkReachableManifestNotFound,
                                latency_ms: Some(latency_ms),
                                primary_url: target_url.to_string(),
                                primary_status_code: primary_err.http_status_code(),
                                primary_error: Some(primary_err.to_string()),
                                fallback_url: Some(fallback_trimmed.to_string()),
                                fallback_status_code: Some(fb_resp.status_code),
                                fallback_error: None,
                                active_mirror_name: fb_resp.active_mirror_name,
                                final_url: Some(fb_resp.final_url),
                                api_probe: None,
                                mirror_probe: Some(mirror_probe),
                                custom_discovery_probe: None,
                            }
                        }
                        Err(fb_err) => {
                            let mirror_probe = ConnectivityLayerProbe {
                                url: fallback_trimmed.to_string(),
                                reachable: false,
                                latency_ms: None,
                                status_code: fb_err.http_status_code(),
                                active_mirror_name: None,
                                error: Some(fb_err.to_string()),
                                suspected_hijack: fb_err.is_suspected_hijack(),
                            };
                            ConnectivityCheckResult {
                                status: ConnectivityCheckStatus::NetworkUnreachable,
                                latency_ms: None,
                                primary_url: target_url.to_string(),
                                primary_status_code: primary_err.http_status_code(),
                                primary_error: Some(primary_err.to_string()),
                                fallback_url: Some(fallback_trimmed.to_string()),
                                fallback_status_code: fb_err.http_status_code(),
                                fallback_error: Some(fb_err.to_string()),
                                active_mirror_name: None,
                                final_url: None,
                                api_probe: None,
                                mirror_probe: Some(mirror_probe),
                                custom_discovery_probe: None,
                            }
                        }
                    };
                }

                let mirror_probe = ConnectivityLayerProbe {
                    url: target_url.to_string(),
                    reachable: false,
                    latency_ms: None,
                    status_code: primary_err.http_status_code(),
                    active_mirror_name: None,
                    error: Some(primary_err.to_string()),
                    suspected_hijack: primary_err.is_suspected_hijack(),
                };
                ConnectivityCheckResult {
                    status: ConnectivityCheckStatus::NetworkUnreachable,
                    latency_ms: None,
                    primary_url: target_url.to_string(),
                    primary_status_code: primary_err.http_status_code(),
                    primary_error: Some(primary_err.to_string()),
                    fallback_url: None,
                    fallback_status_code: None,
                    fallback_error: None,
                    active_mirror_name: None,
                    final_url: None,
                    api_probe: None,
                    mirror_probe: Some(mirror_probe),
                    custom_discovery_probe: None,
                }
            }
        }
    }

    /// 完整三层连通性探测：分别验证并上报直连 API（`allow_mirror = false`, JSON 校验）、
    /// 镜像下载（`allow_mirror = true`, 拒绝 HTML 劫持）与可选自定义发现源（`allow_mirror = true`, JSON 校验）。
    #[must_use]
    pub fn check_connectivity_layered(
        &self,
        api_url: &str,
        mirror_probe_url: &str,
        custom_discovery_url: Option<&str>,
    ) -> ConnectivityCheckResult {
        let api_opts = MirrorRequestOptions::default()
            .with_timeout_override(Duration::from_secs(DEFAULT_DISCOVERY_TIMEOUT_SECS))
            .with_expected_content(ExpectedContentKind::Json);
        let api_probe = self.probe_connectivity_layer(api_url, &api_opts);

        let mirror_opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Binary);
        let mirror_probe = self.probe_connectivity_layer(mirror_probe_url, &mirror_opts);

        let custom_discovery_probe = custom_discovery_url
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(|url| {
                let custom_opts =
                    MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
                self.probe_connectivity_layer(url, &custom_opts)
            });

        let custom_ok = custom_discovery_probe
            .as_ref()
            .is_none_or(|layer| layer.reachable);
        let status = if api_probe.reachable && mirror_probe.reachable && custom_ok {
            ConnectivityCheckStatus::Reachable
        } else if mirror_probe.reachable && api_probe.status_code == Some(404) && custom_ok {
            ConnectivityCheckStatus::NetworkReachableManifestNotFound
        } else {
            ConnectivityCheckStatus::NetworkUnreachable
        };

        let latency_ms = match status {
            ConnectivityCheckStatus::Reachable => api_probe.latency_ms.or(mirror_probe.latency_ms),
            ConnectivityCheckStatus::NetworkReachableManifestNotFound => mirror_probe.latency_ms,
            ConnectivityCheckStatus::NetworkUnreachable => None,
        };

        ConnectivityCheckResult {
            status,
            latency_ms,
            primary_url: api_url.to_string(),
            primary_status_code: api_probe.status_code,
            primary_error: api_probe.error.clone(),
            fallback_url: Some(mirror_probe_url.to_string()),
            fallback_status_code: mirror_probe.status_code,
            fallback_error: mirror_probe.error.clone(),
            active_mirror_name: mirror_probe.active_mirror_name.clone(),
            final_url: if api_probe.reachable {
                Some(api_url.to_string())
            } else if mirror_probe.reachable {
                Some(mirror_probe_url.to_string())
            } else {
                None
            },
            api_probe: Some(api_probe),
            mirror_probe: Some(mirror_probe),
            custom_discovery_probe,
        }
    }

    fn probe_connectivity_layer(
        &self,
        url: &str,
        options: &MirrorRequestOptions,
    ) -> ConnectivityLayerProbe {
        let started = Instant::now();
        match self.get_bytes(url, options, None) {
            Ok(resp) => ConnectivityLayerProbe {
                url: url.to_string(),
                reachable: true,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                status_code: Some(resp.status_code),
                active_mirror_name: resp.active_mirror_name,
                error: None,
                suspected_hijack: false,
            },
            Err(err) => ConnectivityLayerProbe {
                url: url.to_string(),
                reachable: false,
                latency_ms: None,
                status_code: err.http_status_code(),
                active_mirror_name: None,
                error: Some(err.to_string()),
                suspected_hijack: err.is_suspected_hijack(),
            },
        }
    }
}

/// 分层连通性自检状态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectivityCheckStatus {
    /// 目标地址本身直接可达（HTTP 2xx / 304）。
    Reachable,
    /// 网络与镜像节点可达，但目标清单地址返回 HTTP 404。
    NetworkReachableManifestNotFound,
    /// 网络或 TLS 不可达（或 404 回退默认探针同样失败）。
    NetworkUnreachable,
}

/// 单层连通性探测结果（区分直连 API、镜像下载与自定义发现源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectivityLayerProbe {
    /// 探测目标 URL。
    pub url: String,
    /// 是否可达且通过内容合法性校验。
    pub reachable: bool,
    /// 成功路径的往返耗时（毫秒）；失败时为 `None`。
    pub latency_ms: Option<u64>,
    /// HTTP 状态码（若有）。
    pub status_code: Option<u16>,
    /// 最终命中的镜像规则名称（直连或失败时为 `None`）。
    pub active_mirror_name: Option<String>,
    /// 失败诊断信息（成功时为 `None`）。
    pub error: Option<String>,
    /// 是否命中疑似 HTML 劫持 / Captive Portal 拦截。
    pub suspected_hijack: bool,
}

/// 分层连通性自检结果，明确区分清单路径 404、劫持拦截与各层网络故障。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectivityCheckResult {
    /// 分层连通性判定状态。
    pub status: ConnectivityCheckStatus,
    /// 成功路径的往返耗时（毫秒）；不可达时为 `None`。
    pub latency_ms: Option<u64>,
    /// 主目标探测 URL（如更新清单地址）。
    pub primary_url: String,
    /// 主目标探测返回的 HTTP 状态码（若有）。
    pub primary_status_code: Option<u16>,
    /// 主目标探测失败诊断信息（成功时为 `None`）。
    pub primary_error: Option<String>,
    /// 触发 404 回退时使用的默认连通性探针 URL。
    pub fallback_url: Option<String>,
    /// 回退探针返回的 HTTP 状态码（若有）。
    pub fallback_status_code: Option<u16>,
    /// 回退探针失败诊断信息（若有）。
    pub fallback_error: Option<String>,
    /// 最终命中的镜像规则名称（直连原站或失败时为 `None`）。
    pub active_mirror_name: Option<String>,
    /// 最终成功响应的 URL（若有）。
    pub final_url: Option<String>,
    /// 直连 API 层探测结果（`check_connectivity_layered` 填充）。
    pub api_probe: Option<ConnectivityLayerProbe>,
    /// 镜像下载层探测结果。
    pub mirror_probe: Option<ConnectivityLayerProbe>,
    /// 可选自定义发现源层探测结果。
    pub custom_discovery_probe: Option<ConnectivityLayerProbe>,
}

impl ConnectivityCheckResult {
    /// 网络与镜像节点是否整体可达（目标直接可达或 404 回退探针可达均返回 `true`）。
    #[must_use]
    pub const fn is_network_reachable(&self) -> bool {
        !matches!(self.status, ConnectivityCheckStatus::NetworkUnreachable)
    }

    /// 是否命中「网络正常但目标清单地址返回 404」分层状态。
    #[must_use]
    pub const fn is_manifest_not_found(&self) -> bool {
        matches!(
            self.status,
            ConnectivityCheckStatus::NetworkReachableManifestNotFound
        )
    }

    /// 生成纯英文、可排查的分层连通性诊断摘要（供上层 UI 展示与复制详情）。
    #[must_use]
    pub fn diagnostic_summary(&self) -> String {
        let mut base = match self.status {
            ConnectivityCheckStatus::Reachable => {
                let status = self
                    .primary_status_code
                    .map_or_else(|| String::from("OK"), |code| format!("HTTP {code}"));
                let latency = self
                    .latency_ms
                    .map_or_else(String::new, |ms| format!(" in {ms} ms"));
                let source = self
                    .active_mirror_name
                    .as_deref()
                    .unwrap_or("direct origin");
                format!("reachable ({status}{latency} via {source})")
            }
            ConnectivityCheckStatus::NetworkReachableManifestNotFound => {
                let fb_status = self
                    .fallback_status_code
                    .map_or_else(|| String::from("OK"), |code| format!("HTTP {code}"));
                let latency = self
                    .latency_ms
                    .map_or_else(String::new, |ms| format!(" in {ms} ms"));
                let source = self
                    .active_mirror_name
                    .as_deref()
                    .unwrap_or("direct origin");
                format!(
                    "network and mirrors reachable ({fb_status}{latency} via {source}), \
                     but manifest URL returned HTTP 404"
                )
            }
            ConnectivityCheckStatus::NetworkUnreachable => {
                let primary = self
                    .primary_error
                    .as_deref()
                    .unwrap_or("request failed without details");
                if let Some(fb_err) = self.fallback_error.as_deref() {
                    format!(
                        "network or TLS unreachable: primary returned {primary}; \
                         fallback probe failed: {fb_err}"
                    )
                } else {
                    format!("network or TLS unreachable: {primary}")
                }
            }
        };

        let mut layers = Vec::new();
        if let Some(api) = &self.api_probe {
            layers.push(format_layer_summary("api", api));
        }
        if let Some(mirror) = &self.mirror_probe {
            layers.push(format_layer_summary("mirror", mirror));
        }
        if let Some(custom) = &self.custom_discovery_probe {
            layers.push(format_layer_summary("custom_discovery", custom));
        }
        if !layers.is_empty() {
            base.push_str(" | layers: ");
            base.push_str(&layers.join(", "));
        }
        base
    }
}

fn format_layer_summary(name: &str, layer: &ConnectivityLayerProbe) -> String {
    if layer.reachable {
        let ms = layer
            .latency_ms
            .map_or_else(String::new, |v| format!(" {v}ms"));
        format!("{name}=ok{ms}")
    } else if layer.suspected_hijack {
        format!("{name}=suspected_hijack")
    } else if let Some(code) = layer.status_code {
        format!("{name}=http_{code}")
    } else {
        format!("{name}=unreachable")
    }
}

fn urls_equivalent(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    matches!((Url::parse(a), Url::parse(b)), (Ok(ua), Ok(ub)) if ua == ub)
}

enum ProbeChainOutcome {
    Finished(MirrorProbeResult),
    FallbackToRangeGet,
}

#[derive(Clone)]
struct TransportCandidate {
    target_url: Url,
    rule_id: Option<String>,
    mirror_name: Option<String>,
    bypass_proxy: bool,
    allow_fallback: bool,
}

struct CompletedPartTransfer {
    status_code: u16,
    final_url: String,
    rule_id: Option<String>,
    active_mirror_name: Option<String>,
}

enum GetCandidateError {
    Failed {
        err: Box<UpdaterError>,
        hop: usize,
        endpoint: String,
    },
    Control(Box<UpdaterError>),
}

enum CandidateAttemptError {
    /// 可重试错误（瞬断 I/O、超时、5xx、429、408）。
    Retryable {
        err: Box<UpdaterError>,
        retry_after: Option<Duration>,
        hop: usize,
        endpoint: String,
    },
    /// 416 区间不可满足，需删除 `.part` 并从 0 重下。
    Reset416AndRetry,
    /// 当前候选不可重试错误（如 404、非法重定向、协议降级、成环或跨镜像总长不匹配），允许回退下一候选。
    Fatal {
        err: Box<UpdaterError>,
        hop: usize,
        endpoint: String,
    },
    /// 控制或硬错误（取消、暂停、本地磁盘 I/O），立即终止整个下载。
    Control(Box<UpdaterError>),
}

fn race_bucket_for_url(origin: &Url) -> String {
    let host = origin.host_str().unwrap_or_default().to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
    ) {
        String::from("github-release")
    } else if host == "raw.githubusercontent.com" {
        String::from("github-raw")
    } else {
        host
    }
}

fn effective_bypass_proxy(
    candidate: &TransportCandidate,
    mirror_origin: Option<&Url>,
    current_url: &Url,
) -> bool {
    candidate.bypass_proxy
        && mirror_origin.is_some_and(|origin| is_same_origin(origin, current_url))
}

/// 将 URL 脱敏为仅保留 `scheme://host[:port]` 的安全诊断形式（剥离凭据、路径与 query）。
fn sanitize_url_for_diag(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("<unknown>");
    if let Some(port) = url.port() {
        format!("{scheme}://{host}:{port}")
    } else {
        format!("{scheme}://{host}")
    }
}

/// 校验初始请求 URL 的协议与主机合法性（仅允许 `http` / `https` 且必须包含有效主机名）。
fn validate_origin_url(url: &Url) -> Result<(), UpdaterError> {
    let scheme = url.scheme();
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(UpdaterError::InvalidUrl(format!(
            "unsupported URL scheme `{scheme}` at `{}`",
            sanitize_url_for_diag(url)
        )));
    }
    if url.host_str().is_none() {
        return Err(UpdaterError::InvalidUrl(format!(
            "URL missing host at `{}`",
            sanitize_url_for_diag(url)
        )));
    }
    Ok(())
}

/// 判断 IPv4 地址是否属于非公网范围（回环、私网、链路本地/云元数据、CGNAT、未指定、广播等）。
fn is_non_public_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || is_cgnat
}

/// 判断 URL 主机是否为回环、私网、链路本地或云元数据等非公网目标（用于防公网重定向 SSRF 逃逸）。
fn is_non_public_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_non_public_ipv4(ip),
        Some(url::Host::Ipv6(ip)) => {
            let seg0 = ip.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || is_ula
                || is_link_local
                || ip.to_ipv4_mapped().is_some_and(is_non_public_ipv4)
        }
        Some(url::Host::Domain(domain)) => {
            let trimmed = domain.trim_end_matches('.');
            trimmed.eq_ignore_ascii_case("localhost")
                || (trimmed.len() > 10
                    && trimmed[trimmed.len() - 10..].eq_ignore_ascii_case(".localhost"))
                || trimmed.eq_ignore_ascii_case("metadata.google.internal")
        }
        None => true,
    }
}

/// 校验重定向目标 URL 的安全性：
/// - 仅允许 `http`/`https` 且必须包含有效主机名；
/// - 严禁 `https -> http` 协议降级与 URL 嵌入明文凭据；
/// - 当当前跳位于公网主机时，严禁重定向至回环、私网、链路本地或云元数据主机（防 SSRF 逃逸）。
fn validate_redirect_target(current_url: &Url, target_url: &Url) -> Result<(), UpdaterError> {
    let target_scheme = target_url.scheme();
    if !target_scheme.eq_ignore_ascii_case("http") && !target_scheme.eq_ignore_ascii_case("https") {
        return Err(UpdaterError::InvalidUrl(format!(
            "unsupported redirect scheme `{target_scheme}` at `{}`",
            sanitize_url_for_diag(target_url)
        )));
    }
    if target_url.host_str().is_none() {
        return Err(UpdaterError::InvalidUrl(format!(
            "redirect target missing host at `{}`",
            sanitize_url_for_diag(target_url)
        )));
    }
    if !target_url.username().is_empty() || target_url.password().is_some() {
        return Err(UpdaterError::InvalidUrl(format!(
            "blocked redirect with embedded credentials at `{}`",
            sanitize_url_for_diag(target_url)
        )));
    }
    if current_url.scheme().eq_ignore_ascii_case("https")
        && target_scheme.eq_ignore_ascii_case("http")
    {
        return Err(UpdaterError::InvalidUrl(format!(
            "blocked protocol downgrade from https to http at `{}`",
            sanitize_url_for_diag(target_url)
        )));
    }
    if !is_non_public_host(current_url) && is_non_public_host(target_url) {
        return Err(UpdaterError::InvalidUrl(format!(
            "blocked SSRF redirect from public host to non-public target `{}`",
            sanitize_url_for_diag(target_url)
        )));
    }
    Ok(())
}

/// 解析单跳 3xx 重定向的 `Location` 头并执行协议校验与环路检测。
fn resolve_redirect_url(
    current_url: &Url,
    status_u16: u16,
    headers: &HeaderMap,
    visited_urls: &mut HashSet<String>,
) -> Result<Url, UpdaterError> {
    let Some(location_val) = headers.get(LOCATION) else {
        return Err(UpdaterError::network(
            "redirect response missing Location header",
            Some(status_u16),
        ));
    };
    let location_str = location_val.to_str().map_err(|_| {
        UpdaterError::InvalidUrl(String::from("redirect Location header is not valid UTF-8"))
    })?;
    let trimmed = location_str.trim();
    if trimmed.is_empty() {
        return Err(UpdaterError::InvalidUrl(String::from(
            "redirect Location header is empty",
        )));
    }
    let resolved = current_url.join(trimmed).map_err(|err| {
        UpdaterError::InvalidUrl(format!("failed to resolve redirect location: {err}"))
    })?;
    validate_redirect_target(current_url, &resolved)?;
    if !visited_urls.insert(resolved.as_str().to_string()) {
        return Err(UpdaterError::RedirectLoop(format!(
            "redirect loop detected at `{}`",
            sanitize_url_for_diag(&resolved)
        )));
    }
    Ok(resolved)
}

fn candidate_diag_label(candidate: &TransportCandidate) -> String {
    match &candidate.rule_id {
        Some(rule_id) => format!("mirror:{rule_id}"),
        None => String::from("origin"),
    }
}

fn format_candidate_failure_trace(
    candidate: &TransportCandidate,
    hop: usize,
    endpoint: &str,
    err: &UpdaterError,
) -> String {
    let label = candidate_diag_label(candidate);
    let reason = match err {
        UpdaterError::Network { message, .. }
        | UpdaterError::SuspectedHijack { message, .. }
        | UpdaterError::RateLimited { message, .. } => message.clone(),
        UpdaterError::RedirectLoop(msg) | UpdaterError::InvalidUrl(msg) => msg.clone(),
        other => other.to_string(),
    };
    format!("{label} hop={hop} {endpoint}: {reason}")
}

fn format_bounded_failure_traces(traces: &[String]) -> String {
    let shown: Vec<&str> = traces
        .iter()
        .take(MAX_FAILURE_TRACE_ENTRIES)
        .map(String::as_str)
        .collect();
    let mut joined = shown.join("; ");
    if traces.len() > MAX_FAILURE_TRACE_ENTRIES {
        let omitted = traces.len() - MAX_FAILURE_TRACE_ENTRIES;
        joined.push_str(&format!("; ... (+{omitted} more)"));
    }
    joined
}

fn attach_failure_traces(err: UpdaterError, traces: &[String]) -> UpdaterError {
    if traces.is_empty() {
        return err;
    }
    match err {
        UpdaterError::Network {
            status_code,
            is_network_related,
            ..
        } => UpdaterError::Network {
            message: format!(
                "all attempted candidates failed [{}]",
                format_bounded_failure_traces(traces)
            ),
            status_code,
            is_network_related,
        },
        UpdaterError::SuspectedHijack {
            status_code,
            content_type,
            ..
        } => UpdaterError::SuspectedHijack {
            message: format!(
                "all attempted candidates failed [{}]",
                format_bounded_failure_traces(traces)
            ),
            status_code,
            content_type,
        },
        UpdaterError::RateLimited { status_code, .. } => UpdaterError::RateLimited {
            message: format!(
                "all attempted candidates failed [{}]",
                format_bounded_failure_traces(traces)
            ),
            status_code,
        },
        other => other,
    }
}

fn err_or_416(url: &str) -> UpdaterError {
    UpdaterError::network(
        format!("HTTP 416 Range Not Satisfiable persisted for `{url}`"),
        Some(416),
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_response_to_file(
    resp: &mut reqwest::blocking::Response,
    file: &mut fs::File,
    initial_offset: u64,
    total_bytes: Option<u64>,
    mirror_name: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    pause_flag: Option<&AtomicBool>,
    on_chunk: &mut Option<DownloadChunkCallback<'_>>,
    hop: usize,
    current_url: &Url,
    low_speed_breaker: Option<(u64, Duration)>,
) -> Result<(), CandidateAttemptError> {
    let mut buf = [0u8; 32 * 1024];
    let mut downloaded = initial_offset;
    let mut speed_window_start = Instant::now();
    let mut speed_window_bytes: u64 = 0;
    loop {
        check_control_flags(cancel_flag, pause_flag)
            .map_err(|e| CandidateAttemptError::Control(Box::new(e)))?;
        match resp.read(&mut buf) {
            Ok(0) => {
                file.flush()
                    .map_err(|e| CandidateAttemptError::Control(Box::new(UpdaterError::Io(e))))?;
                return Ok(());
            }
            Ok(n) => {
                file.write_all(&buf[..n])
                    .map_err(|e| CandidateAttemptError::Control(Box::new(UpdaterError::Io(e))))?;
                let n_u64 = n as u64;
                downloaded = downloaded.saturating_add(n_u64);
                if let Some(cb) = on_chunk.as_mut() {
                    cb(downloaded, total_bytes, mirror_name);
                }
                if let Some((limit_bps, window)) = low_speed_breaker {
                    speed_window_bytes = speed_window_bytes.saturating_add(n_u64);
                    let elapsed = speed_window_start.elapsed();
                    if elapsed >= window {
                        let elapsed_ms = elapsed.as_millis().max(1) as u64;
                        let bps = speed_window_bytes.saturating_mul(1000) / elapsed_ms;
                        if bps < limit_bps {
                            let _ = file.flush();
                            return Err(CandidateAttemptError::Fatal {
                                err: Box::new(UpdaterError::network(
                                    format!(
                                        "mirror throughput too low ({bps} B/s < {limit_bps} B/s), switching candidate"
                                    ),
                                    None,
                                )),
                                hop,
                                endpoint: sanitize_url_for_diag(current_url),
                            });
                        }
                        speed_window_start = Instant::now();
                        speed_window_bytes = 0;
                    }
                }
            }
            Err(io_err) => {
                let _ = file.flush();
                return Err(CandidateAttemptError::Retryable {
                    err: Box::new(UpdaterError::network(
                        format!("stream read interrupted: {io_err}"),
                        None,
                    )),
                    retry_after: None,
                    hop,
                    endpoint: sanitize_url_for_diag(current_url),
                });
            }
        }
    }
}

#[derive(Debug, Clone)]
struct RangeProbeInfo {
    total_bytes: u64,
    final_url: String,
    rule_id: Option<String>,
    active_mirror_name: Option<String>,
    strong_etag: Option<String>,
    last_modified: Option<String>,
    bypass_proxy: bool,
    mirror_origin: Option<Url>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkedRestartReason {
    /// 服务端中途从 206 切换至 200 OK 或不支持分片，回退单流重下。
    FallbackSingleStream,
    /// 强 `ETag` 或远端总长发生变更，丢弃脏 `.part` 并干净重下。
    ValidatorOrLengthChanged,
}

#[derive(Debug, Clone)]
struct ChunkRuntime {
    start: u64,
    end: u64,
    downloaded: u64,
    assigned_worker: Option<usize>,
    started_at: Option<Instant>,
    last_progress_at: Option<Instant>,
    last_bytes_snapshot: u64,
    ema_bps: f64,
    evictions: u8,
    evicted_generation: u64,
}

impl ChunkRuntime {
    const fn is_complete(&self) -> bool {
        self.start.saturating_add(self.downloaded) > self.end
    }

    const fn remaining(&self) -> u64 {
        let cur = self.start.saturating_add(self.downloaded);
        if cur > self.end {
            0
        } else {
            self.end.saturating_sub(cur).saturating_add(1)
        }
    }
}

struct SchedulerState {
    meta: ResumablePartMeta,
    chunks: Vec<ChunkRuntime>,
    cached_final_url: String,
    strong_etag: Option<String>,
    bypass_proxy: bool,
    mirror_origin: Option<Url>,
    url_refresh_generation: u64,
    url_refreshed_once: bool,
    active_workers: usize,
    next_worker_id: usize,
    congestion_cooldown_until: Option<Instant>,
    congestion_signal: bool,
    restart_reason: Option<ChunkedRestartReason>,
    all_done: bool,
    total_bytes_written: u64,
}

/// 判断是否存在未分配分片或满足切分/驱逐条件的在途分片。
fn has_pending_or_stealable(state: &SchedulerState, min_split_size: u64) -> bool {
    let min_victim_rem = min_split_size.saturating_mul(2);
    state.chunks.iter().any(|c| {
        if c.is_complete() {
            return false;
        }
        c.assigned_worker.is_none() || c.remaining() >= min_victim_rem
    })
}

/// 为 worker 分配未领取分片，否则尝试慢连接驱逐或基于 ETA 的动态二分任务窃取。
fn assign_or_steal_chunk(
    state: &mut SchedulerState,
    worker_id: usize,
    min_split_size: u64,
) -> Option<(usize, u64)> {
    let now = Instant::now();

    // 1. 优先领取剩余字节数最大的未分配未完成分片
    let unassigned = state
        .chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_complete() && c.assigned_worker.is_none())
        .max_by_key(|(_, c)| c.remaining())
        .map(|(idx, _)| idx);

    if let Some(idx) = unassigned {
        let c = &mut state.chunks[idx];
        c.assigned_worker = Some(worker_id);
        c.started_at = Some(now);
        c.last_progress_at = Some(now);
        c.last_bytes_snapshot = c.downloaded;
        return Some((idx, c.evicted_generation));
    }

    // 2. 慢连接驱逐（宽限期 4s、低于中位数速率 20% 或停滞、全局无拥塞冷却、单分片上限 2 次）
    let in_cooldown = state
        .congestion_cooldown_until
        .is_some_and(|until| now < until);
    if !in_cooldown {
        let mut positive_rates: Vec<f64> = state
            .chunks
            .iter()
            .filter(|c| !c.is_complete() && c.assigned_worker.is_some() && c.ema_bps > 0.0)
            .map(|c| c.ema_bps)
            .collect();
        if !positive_rates.is_empty() {
            positive_rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let median_bps = positive_rates[positive_rates.len() / 2];
            let grace = Duration::from_secs(STRAGGLER_GRACE_SECS);
            let slow_victim = state
                .chunks
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    if c.is_complete()
                        || c.assigned_worker.is_none()
                        || c.assigned_worker == Some(worker_id)
                        || c.evictions >= MAX_CHUNK_EVICTIONS
                    {
                        return false;
                    }
                    let elapsed = c
                        .started_at
                        .map_or(Duration::ZERO, |t| now.duration_since(t));
                    if elapsed < grace {
                        return false;
                    }
                    let stalled = c
                        .last_progress_at
                        .is_some_and(|t| now.duration_since(t) >= grace);
                    stalled || (c.ema_bps > 0.0 && c.ema_bps < median_bps * STRAGGLER_MEDIAN_RATIO)
                })
                .max_by_key(|(_, c)| c.remaining())
                .map(|(idx, _)| idx);

            if let Some(idx) = slow_victim {
                let c = &mut state.chunks[idx];
                c.evictions = c.evictions.saturating_add(1);
                c.evicted_generation = c.evicted_generation.saturating_add(1);
                c.assigned_worker = Some(worker_id);
                c.started_at = Some(now);
                c.last_progress_at = Some(now);
                c.last_bytes_snapshot = c.downloaded;
                return Some((idx, c.evicted_generation));
            }
        }
    }

    // 3. ETA 优先动态二分任务窃取（remaining >= 2 * min_split_size）
    let min_victim_rem = min_split_size.saturating_mul(2);
    let victim_idx = state
        .chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_complete() && c.remaining() >= min_victim_rem)
        .max_by(|(_, a), (_, b)| {
            let eta_a = a.remaining() as f64 / a.ema_bps.max(MIN_ETA_FLOOR_BPS);
            let eta_b = b.remaining() as f64 / b.ema_bps.max(MIN_ETA_FLOOR_BPS);
            eta_a
                .partial_cmp(&eta_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(idx, _)| idx)?;

    let victim = &mut state.chunks[victim_idx];
    let cur = victim.start.saturating_add(victim.downloaded);
    let rem = victim.remaining();
    let mid = cur.saturating_add(rem / 2);
    if mid <= cur || mid > victim.end {
        return None;
    }
    let old_end = victim.end;
    victim.end = mid - 1;

    let new_idx = state.chunks.len();
    state.chunks.push(ChunkRuntime {
        start: mid,
        end: old_end,
        downloaded: 0,
        assigned_worker: Some(worker_id),
        started_at: Some(now),
        last_progress_at: Some(now),
        last_bytes_snapshot: 0,
        ema_bps: 0.0,
        evictions: 0,
        evicted_generation: 0,
    });
    Some((new_idx, 0))
}

fn build_equal_chunks(total_bytes: u64, count: usize) -> Vec<ResumableChunkMeta> {
    let n = (count.max(1) as u64).min(total_bytes.max(1));
    let base = total_bytes / n;
    let rem = total_bytes % n;
    let mut chunks = Vec::with_capacity(n as usize);
    let mut cursor: u64 = 0;
    for i in 0..n {
        let len = base + u64::from(i < rem);
        let end = cursor + len - 1;
        chunks.push(ResumableChunkMeta {
            start: cursor,
            end,
            downloaded: 0,
        });
        cursor = end + 1;
    }
    chunks
}

fn chunks_cover_total(chunks: &[ResumableChunkMeta], total_bytes: u64) -> bool {
    if chunks.is_empty() || total_bytes == 0 {
        return false;
    }
    let mut expected_start: u64 = 0;
    for chunk in chunks {
        if chunk.start != expected_start || chunk.end < chunk.start {
            return false;
        }
        let len = chunk.len();
        if chunk.downloaded > len {
            return false;
        }
        expected_start = chunk.end.saturating_add(1);
    }
    expected_start == total_bytes
}

fn fresh_part_meta(origin_url: &str, req: &ResumableDownloadRequest) -> ResumablePartMeta {
    ResumablePartMeta {
        origin_url: origin_url.to_string(),
        etag: None,
        strong_etag: None,
        last_modified: None,
        final_url: None,
        total_bytes: req.expected_total_bytes,
        expected_sha256: req.expected_sha256.clone(),
        version: req.version.clone(),
        last_mirror_id: None,
        last_source_url: None,
        chunks: Vec::new(),
    }
}

/// 判定给定 ETag 字符串是否为强校验器（严格拒绝 `W/"..."` 弱 ETag）。
fn is_strong_etag(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && !trimmed.starts_with("W/") && !trimmed.starts_with("w/")
}

/// 从 HTTP 响应头提取强 `ETag`；若缺失或为弱 `ETag` 则返回 `None`。
fn extract_strong_etag(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(ETAG)?.to_str().ok()?.trim();
    is_strong_etag(raw).then(|| raw.to_string())
}

/// 判断响应头是否明确声明 `Transfer-Encoding: chunked`（未知长度场景）。
fn has_chunked_transfer_encoding(headers: &HeaderMap) -> bool {
    headers
        .get_all(TRANSFER_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| s.to_ascii_lowercase().contains("chunked"))
}

/// 位置无关写入整段缓冲区（Unix 使用 `write_at`，Windows 使用 `seek_write`），免共享指针锁。
fn write_all_at(file: &fs::File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(unix)]
        let written = file.write_at(buf, offset)?;
        #[cfg(windows)]
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write chunk bytes at offset",
            ));
        }
        buf = &buf[written..];
        offset = offset.saturating_add(written as u64);
    }
    Ok(())
}

/// 若目标路径存在且为符号链接则直接拒绝，防止下载落盘或断点元信息读写被软链劫持。
fn ensure_not_symlink(path: &Path) -> UpdaterResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(UpdaterError::InvalidConfig(format!(
            "refusing to follow symlink path `{}`",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(UpdaterError::Io(err)),
    }
}

fn load_compatible_part_meta(
    meta_path: &Path,
    part_path: &Path,
    origin_url: &str,
    req: &ResumableDownloadRequest,
) -> ResumablePartMeta {
    let part_is_regular = fs::symlink_metadata(part_path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file());
    if !part_is_regular {
        let _ = fs::remove_file(meta_path);
        return fresh_part_meta(origin_url, req);
    }

    if let Ok((bytes, _, _)) = read_file_bounded_no_symlink(meta_path, MAX_PART_META_BYTES)
        && let Ok(parsed) = serde_json::from_slice::<ResumablePartMeta>(&bytes)
    {
        let compatible = parsed.origin_url == origin_url
            && parsed.expected_sha256 == req.expected_sha256
            && parsed.version == req.version;
        if compatible {
            return parsed;
        }
        // 元信息指向不同制品或版本，安全清理旧 `.part`
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(meta_path);
    }
    fresh_part_meta(origin_url, req)
}

fn update_part_meta_from_response(
    meta: &mut ResumablePartMeta,
    headers: &HeaderMap,
    total_bytes: Option<u64>,
    rule_id: Option<&str>,
    source_url: &str,
) {
    if let Some(etag) = headers.get(ETAG).and_then(|v| v.to_str().ok()) {
        let trimmed = etag.trim();
        if is_strong_etag(trimmed) {
            meta.etag = Some(trimmed.to_string());
            meta.strong_etag = Some(trimmed.to_string());
        } else {
            // 弱 ETag 严禁写入 strong_etag 或用于 If-Range 续传。
            meta.etag = None;
            meta.strong_etag = None;
        }
    }
    if let Some(lm) = headers.get(LAST_MODIFIED).and_then(|v| v.to_str().ok()) {
        meta.last_modified = Some(lm.to_string());
    }
    if total_bytes.is_some() {
        meta.total_bytes = total_bytes;
    }
    meta.last_mirror_id = rule_id.map(ToOwned::to_owned);
    meta.last_source_url = Some(source_url.to_string());
    meta.final_url = Some(source_url.to_string());
}

fn persist_part_meta(meta_path: &Path, meta: &ResumablePartMeta) -> UpdaterResult<()> {
    let json = serde_json::to_string_pretty(meta).map_err(|err| {
        UpdaterError::InvalidConfig(format!(
            "failed to serialize resumable part metadata: {err}"
        ))
    })?;
    write_file_atomic_private(meta_path, json.as_bytes())
}

fn part_file_len(part_path: &Path) -> u64 {
    fs::metadata(part_path).map_or(0, |m| m.len())
}

fn compute_file_sha256_and_len(path: &Path) -> UpdaterResult<(String, u64)> {
    Ok(sha256_file_and_len(path)?)
}

fn atomic_replace_file(src: &Path, dest: &Path) -> UpdaterResult<()> {
    ensure_not_symlink(src)?;
    ensure_not_symlink(dest)?;
    #[cfg(windows)]
    {
        if let Err(rename_err) = fs::rename(src, dest) {
            if fs::symlink_metadata(dest).is_ok() {
                let _ = fs::remove_file(dest);
                fs::rename(src, dest).map_err(UpdaterError::Io)?;
            } else {
                return Err(UpdaterError::Io(rename_err));
            }
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dest).map_err(UpdaterError::Io)?;
    }
    Ok(())
}

const fn is_retryable_status(status: u16) -> bool {
    status == 429 || status == 408 || (status >= 500 && status <= 599)
}

fn default_interruptible_sleep(
    delay: Duration,
    cancel_flag: Option<&AtomicBool>,
    pause_flag: Option<&AtomicBool>,
) -> UpdaterResult<()> {
    let started = Instant::now();
    let step = Duration::from_millis(DEFAULT_RETRY_POLL_STEP_MS);
    loop {
        check_control_flags(cancel_flag, pause_flag)?;
        let elapsed = started.elapsed();
        if elapsed >= delay {
            return Ok(());
        }
        let remaining = delay.saturating_sub(elapsed);
        std::thread::sleep(remaining.min(step));
    }
}

/// 强制剥离跨镜像/跨域场景下的敏感认证请求头。
pub fn strip_sensitive_auth_headers(headers: &mut HeaderMap) {
    headers.remove(AUTHORIZATION);
    headers.remove(COOKIE);
    headers.remove(PROXY_AUTHORIZATION);
    // 防御性移除常见自定义令牌头大小写变体
    let custom_auth = HeaderName::from_static("x-api-key");
    headers.remove(custom_auth);
}

/// 将原始 User-Agent 字符串规范化为严格符合 RFC 9110 可见 ASCII（`0x20..=0x7E`）的安全值。
///
/// `http::HeaderValue::from_str` 会放行 RFC 7230 `obs-text`（`0x80..=0xFF`，例如中文 UTF-8 字节），
/// 但 GitHub Release 资产底层 Azure Blob Storage（`release-assets.githubusercontent.com`）与
/// 多数边缘代理节点会对含非 ASCII 字节的 `User-Agent` 直接返回 HTTP 400 Bad Request。
/// 本函数保留合法 ASCII 标识，对含非 ASCII 的产品段降级回退到 `unbound-updater` 并保留合法版本后缀。
#[must_use]
pub fn sanitize_http_user_agent(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty()
        && trimmed.bytes().all(|b| matches!(b, 0x20..=0x7E))
        && !trimmed.starts_with('/')
    {
        return trimmed.to_owned();
    }

    let sanitize_segment = |segment: &str| -> String {
        let filtered: String = segment
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .collect();
        filtered.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    if let Some((product, rest)) = trimmed.split_once('/') {
        let clean_product = sanitize_segment(product);
        let clean_rest = sanitize_segment(rest);
        let effective_product = if clean_product.chars().any(|c| c.is_ascii_alphanumeric()) {
            clean_product
        } else {
            String::from("unbound-updater")
        };
        if clean_rest.is_empty() {
            effective_product
        } else {
            format!("{effective_product}/{clean_rest}")
        }
    } else {
        let clean = sanitize_segment(trimmed);
        if clean.chars().any(|c| c.is_ascii_alphanumeric()) {
            clean
        } else {
            String::from("unbound-updater")
        }
    }
}

/// 根据 [`NetworkProxyConfig`] 构建统一出站 `reqwest::blocking::Client`。
pub fn build_reqwest_client(
    proxy_cfg: &NetworkProxyConfig,
    force_direct: bool,
    user_agent: &str,
) -> UpdaterResult<Client> {
    build_reqwest_client_with_pool(proxy_cfg, force_direct, user_agent, false, None)
}

/// 根据 [`NetworkProxyConfig`] 构建支持可选 HTTP/1.1 独立连接池的 `reqwest::blocking::Client`。
fn build_reqwest_client_with_pool(
    proxy_cfg: &NetworkProxyConfig,
    force_direct: bool,
    user_agent: &str,
    http1_only: bool,
    max_idle_per_host: Option<usize>,
) -> UpdaterResult<Client> {
    if user_agent.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(UpdaterError::InvalidConfig(String::from(
            "invalid User-Agent header value: contains ASCII control characters",
        )));
    }
    let sanitized_ua = sanitize_http_user_agent(user_agent);
    let mut default_headers = HeaderMap::new();
    let ua_val = HeaderValue::from_str(&sanitized_ua).map_err(|err| {
        UpdaterError::InvalidConfig(format!("invalid User-Agent header value: {err}"))
    })?;
    default_headers.insert(USER_AGENT, ua_val);

    let mut builder = Client::builder()
        .timeout(proxy_cfg.clamped_timeout())
        .redirect(Policy::none())
        .default_headers(default_headers);

    if http1_only {
        builder = builder.http1_only();
    }
    if let Some(cap) = max_idle_per_host {
        builder = builder.pool_max_idle_per_host(cap);
    }

    if force_direct || proxy_cfg.mode == ProxyMode::Direct {
        builder = builder.no_proxy();
    } else if proxy_cfg.mode == ProxyMode::Manual {
        let base_url = proxy_cfg.manual.base_url()?;
        let mut proxy = reqwest::Proxy::all(&base_url).map_err(|err| {
            UpdaterError::InvalidConfig(format!("failed to configure manual proxy: {err}"))
        })?;
        if let Some(auth) = &proxy_cfg.manual.auth
            && auth.has_credentials()
        {
            proxy = proxy.basic_auth(&auth.username, auth.password.as_deref().unwrap_or(""));
        }
        let no_proxy_str = proxy_cfg.effective_no_proxy_string();
        proxy = proxy.no_proxy(reqwest::NoProxy::from_string(&no_proxy_str));
        builder = builder.proxy(proxy);
    }

    builder.build().map_err(|err| {
        UpdaterError::InvalidConfig(format!("failed to construct HTTP client: {err}"))
    })
}

fn check_control_flags(
    cancel_flag: Option<&AtomicBool>,
    pause_flag: Option<&AtomicBool>,
) -> UpdaterResult<()> {
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(UpdaterError::Cancelled);
    }
    if pause_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(UpdaterError::Paused);
    }
    Ok(())
}

fn classify_error_messages(
    is_timeout: bool,
    is_connect: bool,
    has_status: bool,
    chain_messages: &[String],
) -> &'static str {
    let any_contains = |needles: &[&str]| -> bool {
        chain_messages
            .iter()
            .any(|msg| needles.iter().any(|needle| msg.contains(needle)))
    };

    if is_timeout || any_contains(&["timed out", "timeout"]) {
        "timeout"
    } else if any_contains(&["proxy", "socks", "tunnel"]) {
        "proxy connect"
    } else if any_contains(&[
        "dns",
        "failed to lookup address",
        "name or service not known",
        "nodename nor servname",
        "no such host",
        "temporary failure in name resolution",
        "getaddrinfo",
    ]) {
        "dns"
    } else if any_contains(&[
        "tls",
        "ssl",
        "certificate",
        "handshake",
        "schannel",
        "native-tls",
        "rustls",
        "webpki",
    ]) {
        "tls"
    } else if is_connect
        || any_contains(&[
            "connection refused",
            "connection reset",
            "network is unreachable",
            "host is unreachable",
            "error trying to connect",
            "tcp connect",
        ])
    {
        "tcp connect"
    } else if has_status {
        "http status"
    } else {
        "transport"
    }
}

fn sanitize_reqwest_error(err: &reqwest::Error) -> String {
    // 遍历 `source()` 错误链提取脱敏分层分类，严格剥离代理凭据与 query，仅保留 `scheme://host[:port]`
    let mut chain_messages: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    let mut depth: usize = 0;
    while let Some(node) = current {
        chain_messages.push(node.to_string().to_ascii_lowercase());
        depth += 1;
        if depth >= 16 {
            break;
        }
        current = node.source();
    }

    let category = classify_error_messages(
        err.is_timeout(),
        err.is_connect(),
        err.status().is_some(),
        &chain_messages,
    );

    if let Some(status) = err.status() {
        format!("{category} (HTTP {})", status.as_u16())
    } else if let Some(url) = err.url() {
        format!("{category} ({})", sanitize_url_for_diag(url))
    } else {
        String::from(category)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use unbound_updater_core::sha256_hex;

    use crate::network::mirror::MirrorRuleMode;

    static TEST_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "unbound-updater-transport-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn zero_sleep_recorder(log: Arc<Mutex<Vec<Duration>>>) -> BackoffSleeper {
        Arc::new(move |delay, cancel, pause| {
            check_control_flags(cancel, pause)?;
            log.lock().unwrap().push(delay);
            Ok(())
        })
    }

    /// 启动本地一次性/有限次数回环 HTTP 测试桩，记录收到的请求头。
    fn spawn_loopback_server<F>(max_requests: usize, handler: F) -> (String, thread::JoinHandle<()>)
    where
        F: Fn(&str, &[(String, String)]) -> String + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let handle = thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let mut lines = req_text.lines();
                let request_line = lines.next().unwrap_or_default().to_string();
                let mut headers = Vec::new();
                for line in lines {
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                }
                let response = handler(&request_line, &headers);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (base_url, handle)
    }

    #[test]
    fn resumable_download_supports_206_append_200_reset_and_416_complete_or_reset() {
        let dir = unique_temp_dir("range-codes");
        let full_payload = b"0123456789abcdefghij".to_vec();
        let full_sha = sha256_hex(&full_payload);

        // 1) 206 Partial Content 追加续传（同源应携带 Range 与 If-Range）
        let seen_headers_206 = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_206_clone = Arc::clone(&seen_headers_206);
        let payload_206 = full_payload.clone();
        let (base_206, handle_206) = spawn_loopback_server(1, move |_, headers| {
            *seen_206_clone.lock().unwrap() = headers.to_vec();
            let tail = std::str::from_utf8(&payload_206[10..]).unwrap();
            format!(
                "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 10-19/20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                tail.len(),
                tail
            )
        });

        let dest_206 = dir.join("file206.bin");
        let origin_206 = format!("{base_206}/file206.bin");
        fs::write(part_file_path(&dest_206), &full_payload[..10]).unwrap();
        let init_meta = ResumablePartMeta {
            origin_url: origin_206.clone(),
            etag: Some(String::from("\"v1\"")),
            strong_etag: None,
            last_modified: None,
            total_bytes: Some(20),
            expected_sha256: Some(full_sha.clone()),
            version: Some(String::from("2.0.0")),
            last_mirror_id: None,
            last_source_url: Some(origin_206.clone()),
            final_url: None,
            chunks: Vec::new(),
        };
        persist_part_meta(&part_meta_path(&dest_206), &init_meta).unwrap();

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile.clone(), "unbound-updater-test/0.1").unwrap();
        let mut req_206 = ResumableDownloadRequest::public_read_only(dest_206.clone());
        req_206.expected_sha256 = Some(full_sha.clone());
        req_206.version = Some(String::from("2.0.0"));

        let res_206 = client
            .download_to_file_resumable(&origin_206, &req_206, None)
            .unwrap();
        handle_206.join().unwrap();
        assert!(res_206.resumed_from_part);
        assert_eq!(res_206.status_code, 206);
        assert_eq!(fs::read(&dest_206).unwrap(), full_payload);
        assert!(!part_file_path(&dest_206).exists());
        assert!(!part_meta_path(&dest_206).exists());
        let h206 = seen_headers_206.lock().unwrap();
        assert!(h206.iter().any(|(k, v)| k == "range" && v == "bytes=10-"));
        assert!(h206.iter().any(|(k, v)| k == "if-range" && v == "\"v1\""));

        // 2) 200 OK 全量重置截断（服务端不支持 Range 时从 0 重下）
        let payload_200 = full_payload.clone();
        let (base_200, handle_200) = spawn_loopback_server(1, move |_, _| {
            let body = std::str::from_utf8(&payload_200).unwrap();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        });
        let dest_200 = dir.join("file200.bin");
        fs::write(part_file_path(&dest_200), b"stale-prefix").unwrap();
        let mut req_200 = ResumableDownloadRequest::public_read_only(dest_200.clone());
        req_200.expected_sha256 = Some(full_sha.clone());
        let res_200 = client
            .download_to_file_resumable(&format!("{base_200}/file200.bin"), &req_200, None)
            .unwrap();
        handle_200.join().unwrap();
        assert!(!res_200.resumed_from_part);
        assert_eq!(res_200.status_code, 200);
        assert_eq!(fs::read(&dest_200).unwrap(), full_payload);

        // 3) 416 已完整直接通过校验完成
        let (base_416_ok, handle_416_ok) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */20\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
        });
        let dest_416_ok = dir.join("file416ok.bin");
        fs::write(part_file_path(&dest_416_ok), &full_payload).unwrap();
        let mut req_416_ok = ResumableDownloadRequest::public_read_only(dest_416_ok.clone());
        req_416_ok.expected_sha256 = Some(full_sha.clone());
        let res_416_ok = client
            .download_to_file_resumable(&format!("{base_416_ok}/file416ok.bin"), &req_416_ok, None)
            .unwrap();
        handle_416_ok.join().unwrap();
        assert_eq!(fs::read(&dest_416_ok).unwrap(), full_payload);
        assert_eq!(res_416_ok.sha256, full_sha);

        // 4) 416 越界损坏 `.part` 自动重置并重下
        let req_idx = Arc::new(AtomicUsize::new(0));
        let req_idx_clone = Arc::clone(&req_idx);
        let payload_416 = full_payload.clone();
        let (base_416_reset, handle_416_reset) = spawn_loopback_server(2, move |_, _| {
            let idx = req_idx_clone.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                String::from(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */20\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            } else {
                let body = std::str::from_utf8(&payload_416).unwrap();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
        });
        let dest_416_reset = dir.join("file416reset.bin");
        fs::write(
            part_file_path(&dest_416_reset),
            b"corrupt-and-oversized-part-content-beyond-20-bytes",
        )
        .unwrap();
        let mut req_416_reset = ResumableDownloadRequest::public_read_only(dest_416_reset.clone());
        req_416_reset.expected_sha256 = Some(full_sha);
        let _ = client
            .download_to_file_resumable(
                &format!("{base_416_reset}/file416reset.bin"),
                &req_416_reset,
                None,
            )
            .unwrap();
        handle_416_reset.join().unwrap();
        assert_eq!(fs::read(&dest_416_reset).unwrap(), full_payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_mirror_resume_omits_if_range_and_validates_content_range_total_length() {
        let dir = unique_temp_dir("cross-mirror");
        let full_payload = b"AAAAABBBBBCCCCCDDDDD".to_vec();
        let full_sha = sha256_hex(&full_payload);

        // 镜像 1 返回错误的总长度（Content-Range 宣称总长 999 而非 20），应被拒绝并切至镜像 2
        let (bad_mirror, bad_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/999\r\nContent-Length: 10\r\nConnection: close\r\n\r\nXXXXXXXXXX",
            )
        });

        // 镜像 2 校验未携带旧镜像的 If-Range，并返回正确总长 20 的后半段
        let seen_m2_headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_m2_clone = Arc::clone(&seen_m2_headers);
        let tail = std::str::from_utf8(&full_payload[10..])
            .unwrap()
            .to_string();
        let (good_mirror, good_handle) = spawn_loopback_server(1, move |_, headers| {
            *seen_m2_clone.lock().unwrap() = headers.to_vec();
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                tail.len(),
                tail
            )
        });

        let dest = dir.join("cross.bin");
        let origin_url = "http://origin.invalid/pkg/cross.bin";
        fs::write(part_file_path(&dest), &full_payload[..10]).unwrap();
        persist_part_meta(
            &part_meta_path(&dest),
            &ResumablePartMeta {
                origin_url: String::from(origin_url),
                etag: Some(String::from("\"old-mirror-etag\"")),
                strong_etag: None,
                last_modified: None,
                total_bytes: Some(20),
                expected_sha256: Some(full_sha.clone()),
                version: None,
                last_mirror_id: Some(String::from("previous-mirror")),
                last_source_url: Some(String::from("http://prev-mirror.invalid/pkg/cross.bin")),
                final_url: None,
                chunks: Vec::new(),
            },
        )
        .unwrap();

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![
            UrlMirrorRule {
                id: String::from("m-bad-len"),
                name: String::from("Bad Length Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.invalid")],
                target: bad_mirror,
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("m-good"),
                name: String::from("Good Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.invalid")],
                target: good_mirror,
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        ];

        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1")
            .unwrap()
            .with_backoff_sleeper(zero_sleep_recorder(sleeps));
        let mut req = ResumableDownloadRequest::public_read_only(dest.clone())
            .with_concurrency(ResolvedDownloadConcurrency::Fixed(1));
        req.expected_sha256 = Some(full_sha);

        let res = client
            .download_to_file_resumable(origin_url, &req, None)
            .unwrap();
        bad_handle.join().unwrap();
        good_handle.join().unwrap();

        assert_eq!(res.active_mirror_name.as_deref(), Some("Good Mirror"));
        assert_eq!(fs::read(&dest).unwrap(), full_payload);
        // 跨镜像切换不得携带旧镜像 ETag 的 If-Range
        let m2_headers = seen_m2_headers.lock().unwrap();
        assert!(
            m2_headers
                .iter()
                .any(|(k, v)| k == "range" && v == "bytes=10-")
        );
        assert!(!m2_headers.iter().any(|(k, _)| k == "if-range"));
        // 故障镜像应被记录会话失败降权
        assert_eq!(
            client
                .health_tracker()
                .lock()
                .unwrap()
                .record("m-bad-len")
                .map(|r| r.consecutive_failures),
            Some(1)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_backoff_honors_retry_after_switches_candidate_and_interrupts_on_pause() {
        let dir = unique_temp_dir("retry-backoff");
        let full_payload = b"retry-switch-success".to_vec();
        let full_sha = sha256_hex(&full_payload);

        // 候选 1 连续返回 429 (Retry-After: 3) 与 2 次 503，耗尽 2 次重试后应切至候选 2
        let m1_calls = Arc::new(AtomicUsize::new(0));
        let m1_calls_clone = Arc::clone(&m1_calls);
        let (m1_base, m1_handle) = spawn_loopback_server(3, move |_, _| {
            let n = m1_calls_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                String::from(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            } else {
                String::from(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            }
        });

        let payload_m2 = full_payload.clone();
        let (m2_base, m2_handle) = spawn_loopback_server(1, move |_, _| {
            let body = std::str::from_utf8(&payload_m2).unwrap();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![
            UrlMirrorRule {
                id: String::from("m1-flaky"),
                name: String::from("Flaky Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.invalid")],
                target: m1_base,
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("m2-ok"),
                name: String::from("Healthy Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.invalid")],
                target: m2_base,
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        ];

        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1")
            .unwrap()
            .with_backoff_sleeper(zero_sleep_recorder(Arc::clone(&sleeps)));

        let dest = dir.join("retry.bin");
        let mut req = ResumableDownloadRequest::public_read_only(dest.clone())
            .with_concurrency(ResolvedDownloadConcurrency::Fixed(1));
        req.expected_sha256 = Some(full_sha);
        req.retry_policy = RetryPolicy {
            max_retries: 2,
            base_delay_ms: 500,
            max_delay_ms: 5_000,
        };

        let res = client
            .download_to_file_resumable("http://origin.invalid/retry.bin", &req, None)
            .unwrap();
        m1_handle.join().unwrap();
        m2_handle.join().unwrap();

        assert_eq!(m1_calls.load(Ordering::SeqCst), 3);
        assert_eq!(res.retry_count, 2);
        assert_eq!(res.active_mirror_name.as_deref(), Some("Healthy Mirror"));
        assert_eq!(fs::read(&dest).unwrap(), full_payload);
        let recorded_sleeps = sleeps.lock().unwrap().clone();
        assert_eq!(recorded_sleeps.len(), 2);
        // 首次 429 应严格遵守 Retry-After: 3s
        assert_eq!(recorded_sleeps[0], Duration::from_secs(3));
        // 第二次 503 应走 Full Jitter 指数退避（0..=1000ms）
        assert!(recorded_sleeps[1] <= Duration::from_millis(1000));

        // 退避期间触发暂停令牌应立即中断，绝不继续发起后续重试
        let (pause_base, pause_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
        });
        let pause_flag = Arc::new(AtomicBool::new(false));
        let pause_flag_in_sleeper = Arc::clone(&pause_flag);
        let pause_sleeper: BackoffSleeper = Arc::new(move |_delay, cancel, pause| {
            // 模拟退避等待期间收到外部暂停信号
            pause_flag_in_sleeper.store(true, Ordering::SeqCst);
            check_control_flags(cancel, pause)
        });
        let mut p2 = SharedNetworkProfile::default();
        p2.proxy.mode = ProxyMode::Direct;
        let pause_client = MirrorHttpClient::new(p2, "unbound-updater-test/0.1")
            .unwrap()
            .with_backoff_sleeper(pause_sleeper);
        let mut pause_req = ResumableDownloadRequest::public_read_only(dir.join("paused.bin"))
            .with_concurrency(ResolvedDownloadConcurrency::Fixed(1));
        pause_req.options.pause_flag = Some(pause_flag);
        let err = pause_client
            .download_to_file_resumable(&format!("{pause_base}/paused.bin"), &pause_req, None)
            .unwrap_err();
        pause_handle.join().unwrap();
        assert!(matches!(err, UpdaterError::Paused));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumed_part_checksum_mismatch_triggers_single_clean_redownload() {
        let dir = unique_temp_dir("redownload-on-bad-hash");
        let good_payload = b"0123456789GOOD_TAIL!".to_vec();
        let good_sha = sha256_hex(&good_payload);

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_clone = Arc::clone(&call_count);
        let payload_clone = good_payload.clone();
        let (base, handle) = spawn_loopback_server(2, move |_, headers| {
            let n = call_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // 第一次是续传：拼接损坏的本地前缀 + 正常后半段 -> 终态 SHA-256 必失败
                assert!(
                    headers
                        .iter()
                        .any(|(k, v)| k == "range" && v == "bytes=10-")
                );
                let tail = std::str::from_utf8(&payload_clone[10..]).unwrap();
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    tail.len(),
                    tail
                )
            } else {
                // 第二次必须是删除 `.part` 后的干净全量重下（不带 Range）
                assert!(!headers.iter().any(|(k, _)| k == "range"));
                let body = std::str::from_utf8(&payload_clone).unwrap();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
        });

        let dest = dir.join("verify.bin");
        // 预先写入内容被破坏的 10 字节 `.part`
        fs::write(part_file_path(&dest), b"CORRUPTED!").unwrap();

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let mut req = ResumableDownloadRequest::public_read_only(dest.clone());
        req.expected_sha256 = Some(good_sha.clone());

        let res = client
            .download_to_file_resumable(&format!("{base}/verify.bin"), &req, None)
            .unwrap();
        handle.join().unwrap();

        assert_eq!(call_count.load(Ordering::SeqCst), 2);
        assert_eq!(res.sha256, good_sha);
        assert!(!res.resumed_from_part);
        assert_eq!(fs::read(&dest).unwrap(), good_payload);
        assert!(!part_file_path(&dest).exists());
        assert!(!part_meta_path(&dest).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_rewrite_strips_auth_and_cookie_headers_and_preserves_query() {
        let seen_req = Arc::new(Mutex::new((String::new(), Vec::<(String, String)>::new())));
        let seen_clone = Arc::clone(&seen_req);

        let (mirror_base, mirror_handle) = spawn_loopback_server(1, move |req_line, headers| {
            let mut guard = seen_clone.lock().unwrap();
            *guard = (req_line.to_string(), headers.to_vec());
            let body = "mirrored-ok";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("m-local"),
            name: String::from("Local Test Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: mirror_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: false,
            last_latency_ms: None,
            builtin: false,
        });

        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let mut opts = MirrorRequestOptions::public_read_only();
        opts.headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token"),
        );
        opts.headers
            .insert(COOKIE, HeaderValue::from_static("session=xyz"));

        let resp = client
            .get_bytes(
                "http://origin.invalid/releases/v1/pkg.bin?sig=abc&exp=42",
                &opts,
                None,
            )
            .unwrap();
        mirror_handle.join().unwrap();

        assert_eq!(resp.bytes, b"mirrored-ok");
        assert_eq!(
            resp.active_mirror_name.as_deref(),
            Some("Local Test Mirror")
        );

        let (req_line, headers) = seen_req.lock().unwrap().clone();
        assert!(req_line.contains("/releases/v1/pkg.bin?sig=abc&exp=42"));
        assert!(!headers.iter().any(|(k, _)| k == "authorization"));
        assert!(!headers.iter().any(|(k, _)| k == "cookie"));
    }

    #[test]
    fn mirror_failure_falls_back_to_origin_and_cross_origin_302_strips_auth() {
        // 1. 故障镜像始终返回 503
        let (bad_mirror, bad_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
        });

        // 2. 跨域目标服务器检查 Authorization 是否已被剥离
        let seen_target_headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_target_clone = Arc::clone(&seen_target_headers);
        let (target_base, target_handle) = spawn_loopback_server(1, move |_, headers| {
            *seen_target_clone.lock().unwrap() = headers.to_vec();
            let body = "origin-final";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        });

        // 3. 原站返回 302 指向跨域目标（不同端口即跨域）
        let redirect_loc = format!("{target_base}/final.bin?ok=1");
        let (origin_base, origin_handle) = spawn_loopback_server(1, move |_, _| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {redirect_loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("bad-m"),
            name: String::from("Bad Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![origin_base.clone()],
            target: bad_mirror,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        });

        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let mut opts = MirrorRequestOptions::public_read_only();
        opts.headers
            .insert(AUTHORIZATION, HeaderValue::from_static("Bearer topsecret"));

        let resp = client
            .get_bytes(&format!("{origin_base}/start"), &opts, None)
            .unwrap();
        bad_handle.join().unwrap();
        origin_handle.join().unwrap();
        target_handle.join().unwrap();

        assert_eq!(resp.bytes, b"origin-final");
        let final_headers = seen_target_headers.lock().unwrap();
        assert!(!final_headers.iter().any(|(k, _)| k == "authorization"));
    }

    #[test]
    fn redirect_loop_is_detected_and_rejected() {
        let (loop_base, handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 302 Found\r\nLocation: /self\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
        });
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let err = client
            .get_bytes(
                &format!("{loop_base}/self"),
                &MirrorRequestOptions::public_read_only(),
                None,
            )
            .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, UpdaterError::RedirectLoop(_)));
    }

    #[test]
    fn manual_probe_falls_back_from_head_405_to_range_get() {
        let (probe_base, handle) = spawn_loopback_server(2, |req_line, headers| {
            if req_line.starts_with("HEAD ") {
                String::from(
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            } else {
                let has_range = headers
                    .iter()
                    .any(|(k, v)| k == "range" && v == "bytes=0-0");
                if has_range {
                    String::from(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx",
                    )
                } else {
                    String::from(
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                }
            }
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let rule = UrlMirrorRule {
            id: String::from("probe-r"),
            name: String::from("Probe Rule"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: probe_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let result = client.probe_mirror_rule(&rule, Some("http://origin.invalid/health"));
        handle.join().unwrap();

        assert!(result.reachable);
        assert_eq!(result.method_used, "GET(Range)");
        assert_eq!(result.status_code, Some(206));
        assert!(result.latency_ms.is_some());
    }

    #[test]
    fn redirect_validation_enforces_http_https_and_blocks_https_downgrade() {
        let https_cur = Url::parse("https://mirror.example/file?token=secret").unwrap();
        let http_target = Url::parse("http://cdn.example/file?sig=123").unwrap();
        let ftp_target = Url::parse("ftp://cdn.example/file").unwrap();
        let https_target = Url::parse("https://cdn.example/file?sig=123").unwrap();

        let downgrade_err = validate_redirect_target(&https_cur, &http_target).unwrap_err();
        let downgrade_msg = downgrade_err.to_string();
        assert!(downgrade_msg.contains("downgrade"));
        assert!(!downgrade_msg.contains("sig=123"));

        let scheme_err = validate_redirect_target(&https_cur, &ftp_target).unwrap_err();
        assert!(
            scheme_err
                .to_string()
                .contains("unsupported redirect scheme")
        );

        assert!(validate_redirect_target(&https_cur, &https_target).is_ok());
    }

    #[test]
    fn execute_get_mirror_redirect_anomalies_fall_back_to_origin_and_record_failure() {
        // 镜像 1：返回重定向环
        let (loop_mirror, loop_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 302 Found
Location: /start
Content-Length: 0
Connection: close

",
            )
        });
        // 镜像 2：返回非法非 HTTP 协议跳转
        let (bad_scheme_mirror, bad_scheme_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 302 Found
Location: ftp://evil.invalid/pkg.bin
Content-Length: 0
Connection: close

",
            )
        });
        // 镜像 3：缺失 Location 头
        let (no_loc_mirror, no_loc_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 302 Found
Content-Length: 0
Connection: close

",
            )
        });
        // 原站正常返回 200
        let (origin_base, origin_handle) = spawn_loopback_server(1, |_, _| {
            let body = "origin-survived";
            format!(
                "HTTP/1.1 200 OK
Content-Length: {}
Connection: close

{}",
                body.len(),
                body
            )
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![
            UrlMirrorRule {
                id: String::from("m-loop"),
                name: String::from("Loop Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![origin_base.clone()],
                target: loop_mirror,
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("m-scheme"),
                name: String::from("Bad Scheme Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![origin_base.clone()],
                target: bad_scheme_mirror,
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("m-noloc"),
                name: String::from("Missing Location Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![origin_base.clone()],
                target: no_loc_mirror,
                priority: 30,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        ];

        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let resp = client
            .get_bytes(
                &format!("{origin_base}/start"),
                &MirrorRequestOptions::public_read_only(),
                None,
            )
            .unwrap();

        loop_handle.join().unwrap();
        bad_scheme_handle.join().unwrap();
        no_loc_handle.join().unwrap();
        origin_handle.join().unwrap();

        assert_eq!(resp.bytes, b"origin-survived");
        assert_eq!(resp.active_mirror_name, None);
        let tracker = client.health_tracker();
        let guard = tracker.lock().unwrap();
        assert_eq!(
            guard.record("m-loop").map(|r| r.consecutive_failures),
            Some(1)
        );
        assert_eq!(
            guard.record("m-scheme").map(|r| r.consecutive_failures),
            Some(1)
        );
        assert_eq!(
            guard.record("m-noloc").map(|r| r.consecutive_failures),
            Some(1)
        );
    }

    #[test]
    fn bypass_proxy_applies_only_to_mirror_origin_and_cross_origin_redirect_uses_proxy() {
        // 1. 本地回环 HTTP 代理桩：拦截跳离镜像域后的跨域请求
        let proxy_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let proxy_seen_clone = Arc::clone(&proxy_seen);
        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let proxy_handle = thread::spawn(move || {
            let Ok((mut stream, _)) = proxy_listener.accept() else {
                return;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&buf[..n]);
            let first_line = req_text.lines().next().unwrap_or_default().to_string();
            proxy_seen_clone.lock().unwrap().push(first_line);
            let body = "intercepted-by-proxy";
            let resp = format!(
                "HTTP/1.1 200 OK
Content-Length: {}
Connection: close

{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        // 2. 镜像桩（开启 bypass_proxy）：首跳直连命中后 302 跳转至跨域外部主机
        let mirror_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let mirror_seen_clone = Arc::clone(&mirror_seen);
        let (mirror_base, mirror_handle) = spawn_loopback_server(1, move |req_line, _| {
            mirror_seen_clone.lock().unwrap().push(req_line.to_string());
            String::from(
                "HTTP/1.1 302 Found
Location: http://cdn.redirect-target.invalid/release/app.bin?sig=secret
Content-Length: 0
Connection: close

",
            )
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Manual;
        profile.proxy.manual.host = String::from("127.0.0.1");
        profile.proxy.manual.port = proxy_port;
        profile.mirror_rules = vec![UrlMirrorRule {
            id: String::from("m-bypass"),
            name: String::from("Bypass Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: mirror_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: false,
            last_latency_ms: None,
            builtin: false,
        }];

        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let resp = client
            .get_bytes(
                "http://origin.invalid/release/app.bin",
                &MirrorRequestOptions::public_read_only(),
                None,
            )
            .unwrap();

        mirror_handle.join().unwrap();
        proxy_handle.join().unwrap();

        assert_eq!(resp.bytes, b"intercepted-by-proxy");
        assert_eq!(mirror_seen.lock().unwrap().len(), 1);
        let proxied = proxy_seen.lock().unwrap();
        assert_eq!(proxied.len(), 1);
        assert!(
            proxied[0].contains("http://cdn.redirect-target.invalid/release/app.bin?sig=secret"),
            "cross-origin hop must revert to manual proxy, got: {}",
            proxied[0]
        );
    }

    #[test]
    fn sanitize_error_classifies_layers_and_aggregates_bounded_redacted_traces() {
        assert_eq!(classify_error_messages(true, false, false, &[]), "timeout");
        assert_eq!(
            classify_error_messages(
                false,
                true,
                false,
                &[String::from("proxy connect error: tunnel failed")]
            ),
            "proxy connect"
        );
        assert_eq!(
            classify_error_messages(
                false,
                true,
                false,
                &[String::from(
                    "dns error: failed to lookup address information"
                )]
            ),
            "dns"
        );
        assert_eq!(
            classify_error_messages(
                false,
                false,
                false,
                &[String::from("tls handshake certificate verify failed")]
            ),
            "tls"
        );
        assert_eq!(
            classify_error_messages(
                false,
                true,
                false,
                &[String::from("tcp connect error: connection refused")]
            ),
            "tcp connect"
        );
        assert_eq!(
            classify_error_messages(false, false, true, &[]),
            "http status"
        );
        assert_eq!(
            classify_error_messages(false, false, false, &[String::from("unexpected eof")]),
            "transport"
        );

        let raw_url =
            Url::parse("https://alice:topsecret@mirror.example:8443/path?token=xyz#frag").unwrap();
        assert_eq!(
            sanitize_url_for_diag(&raw_url),
            "https://mirror.example:8443"
        );

        // 多候选全部失败时，错误消息应汇总脱敏轨迹且绝不泄露 query 中的敏感参数
        let (m1_base, m1_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 503 Service Unavailable
Content-Length: 0
Connection: close

",
            )
        });
        let (origin_base, origin_handle) = spawn_loopback_server(1, |_, _| {
            String::from(
                "HTTP/1.1 502 Bad Gateway
Content-Length: 0
Connection: close

",
            )
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![UrlMirrorRule {
            id: String::from("m1-fail"),
            name: String::from("Failing Mirror 1"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![origin_base.clone()],
            target: m1_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        }];

        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let err = client
            .get_bytes(
                &format!("{origin_base}/manifest.json?api_secret=topsecret"),
                &MirrorRequestOptions::public_read_only(),
                None,
            )
            .unwrap_err();
        m1_handle.join().unwrap();
        origin_handle.join().unwrap();

        let msg = err.to_string();
        assert!(
            msg.contains("mirror:m1-fail"),
            "trace missing mirror id: {msg}"
        );
        assert!(msg.contains("origin"), "trace missing origin: {msg}");
        assert!(msg.contains("hop=0"), "trace missing hop index: {msg}");
        assert!(!msg.contains("topsecret"), "query secret leaked: {msg}");
    }

    #[test]
    fn probe_mirror_rule_follows_up_to_three_redirects_and_eliminates_false_green() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        // 1. 首跳 302 -> 200：真实可达
        let (ok_base, ok_handle) = spawn_loopback_server(2, |req_line, _| {
            if req_line.contains("/step1") {
                String::from(
                    "HTTP/1.1 302 Found
Location: /final
Content-Length: 0
Connection: close

",
                )
            } else {
                String::from(
                    "HTTP/1.1 200 OK
Content-Length: 0
Connection: close

",
                )
            }
        });
        let ok_rule = UrlMirrorRule {
            id: String::from("probe-ok"),
            name: String::from("Probe 302 OK"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: ok_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let ok_res = client.probe_mirror_rule(&ok_rule, Some("http://origin.invalid/step1"));
        ok_handle.join().unwrap();
        assert!(ok_res.reachable);
        assert_eq!(ok_res.status_code, Some(200));

        // 2. 首跳 302 -> 503：必须判为不可达，杜绝首跳假绿
        let (bad_base, bad_handle) = spawn_loopback_server(2, |req_line, _| {
            if req_line.contains("/step1") {
                String::from(
                    "HTTP/1.1 302 Found
Location: /dead
Content-Length: 0
Connection: close

",
                )
            } else {
                String::from(
                    "HTTP/1.1 503 Service Unavailable
Content-Length: 0
Connection: close

",
                )
            }
        });
        let bad_rule = UrlMirrorRule {
            id: String::from("probe-false-green"),
            name: String::from("Probe False Green"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: bad_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let bad_res = client.probe_mirror_rule(&bad_rule, Some("http://origin.invalid/step1"));
        bad_handle.join().unwrap();
        assert!(!bad_res.reachable);
        assert_eq!(bad_res.status_code, Some(503));

        // 3. 连续 4 跳 302（超过最大 3 跳上限）：必须判为不可达
        let hop_idx = Arc::new(AtomicUsize::new(0));
        let hop_idx_clone = Arc::clone(&hop_idx);
        let (deep_base, deep_handle) = spawn_loopback_server(4, move |_, _| {
            let next = hop_idx_clone.fetch_add(1, Ordering::SeqCst) + 1;
            format!(
                "HTTP/1.1 302 Found
Location: /hop{next}
Content-Length: 0
Connection: close

"
            )
        });
        let deep_rule = UrlMirrorRule {
            id: String::from("probe-deep"),
            name: String::from("Probe Too Many Hops"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: deep_base,
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let deep_res = client.probe_mirror_rule(&deep_rule, Some("http://origin.invalid/hop0"));
        deep_handle.join().unwrap();
        assert!(!deep_res.reachable);
        assert!(
            deep_res
                .error
                .as_deref()
                .is_some_and(|e| e.contains("maximum probe redirect limit"))
        );
    }

    #[test]
    fn probe_mirror_rule_falls_back_to_range_get_on_head_400_403_405_501() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        for (code, reason) in [
            (400u16, "Bad Request"),
            (403u16, "Forbidden"),
            (405u16, "Method Not Allowed"),
            (501u16, "Not Implemented"),
        ] {
            let saw_range_get = Arc::new(AtomicBool::new(false));
            let saw_range_get_clone = Arc::clone(&saw_range_get);
            let (base, handle) = spawn_loopback_server(2, move |req_line, headers| {
                if req_line.starts_with("HEAD ") {
                    format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    let has_range = headers.iter().any(|(k, v)| {
                        k.eq_ignore_ascii_case("range") && v.eq_ignore_ascii_case("bytes=0-0")
                    });
                    if req_line.starts_with("GET ") && has_range {
                        saw_range_get_clone.store(true, Ordering::SeqCst);
                        String::from(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/16\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
                        )
                    } else {
                        String::from(
                            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                    }
                }
            });

            let rule = UrlMirrorRule {
                id: format!("probe-fallback-{code}"),
                name: format!("Probe Fallback {code}"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.invalid")],
                target: base,
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            };

            let res = client.probe_mirror_rule(&rule, Some("http://origin.invalid/manifest.json"));
            assert!(
                res.reachable,
                "HEAD {code} should fall back to Range GET and succeed: {res:?}"
            );
            handle.join().unwrap();
            assert_eq!(res.method_used, "GET(Range)");
            assert_eq!(res.status_code, Some(206));
            assert!(
                saw_range_get.load(Ordering::SeqCst),
                "server must observe GET with Range: bytes=0-0 after HEAD {code}"
            );
        }
    }

    #[test]
    fn probe_mirror_rule_falls_back_to_default_probe_origin_on_explicit_404() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        let seen_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_requests_clone = Arc::clone(&seen_requests);
        let (base, handle) = spawn_loopback_server(2, move |req_line, _| {
            seen_requests_clone
                .lock()
                .unwrap()
                .push(req_line.to_string());
            if req_line.contains("/releases/latest/download/update-manifest.json") {
                String::from(
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            } else {
                String::from("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            }
        });

        let rule = UrlMirrorRule {
            id: String::from("probe-explicit-404-fallback"),
            name: String::from("Probe 404 Fallback"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("origin.invalid")],
            target: base.clone(),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };

        let res = client.probe_mirror_rule(
            &rule,
            Some("https://origin.invalid/releases/latest/download/update-manifest.json"),
        );
        assert!(
            res.reachable,
            "explicit 404 should fall back to default_probe_origin_url and succeed: {res:?}"
        );
        handle.join().unwrap();

        assert_eq!(res.status_code, Some(200));
        assert!(res.latency_ms.is_some());
        assert_eq!(res.probed_url, format!("{base}/"));

        let requests = seen_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("/releases/latest/download/update-manifest.json"));
        assert!(requests[1].starts_with("HEAD / "));
    }

    #[test]
    fn check_connectivity_with_fallback_reports_manifest_404_when_default_probe_succeeds() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        let (base, handle) = spawn_loopback_server(2, |req_line, _| {
            if req_line.contains("/releases/latest/download/update-manifest.json") {
                String::from(
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            } else {
                String::from("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            }
        });

        let target_url = format!("{base}/releases/latest/download/update-manifest.json");
        let fallback_url = format!("{base}/probe/readme.md");
        let res = client.check_connectivity_with_fallback(
            &target_url,
            &fallback_url,
            &MirrorRequestOptions::default(),
        );
        handle.join().unwrap();

        assert_eq!(
            res.status,
            ConnectivityCheckStatus::NetworkReachableManifestNotFound
        );
        assert!(res.is_network_reachable());
        assert!(res.is_manifest_not_found());
        assert_eq!(res.primary_status_code, Some(404));
        assert_eq!(res.fallback_status_code, Some(200));
        assert_eq!(res.fallback_url.as_deref(), Some(fallback_url.as_str()));
        assert!(res.fallback_error.is_none());
        assert!(res.latency_ms.is_some());
        let summary = res.diagnostic_summary();
        assert!(
            summary.contains("HTTP 404"),
            "unexpected summary: {summary}"
        );
        assert!(
            summary.contains("reachable"),
            "unexpected summary: {summary}"
        );
    }

    #[test]
    fn check_connectivity_with_fallback_reports_unreachable_when_default_probe_also_fails() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        let (base, handle) = spawn_loopback_server(2, |req_line, _| {
            if req_line.contains("/releases/latest/download/update-manifest.json") {
                String::from(
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            } else {
                String::from(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            }
        });

        let target_url = format!("{base}/releases/latest/download/update-manifest.json");
        let fallback_url = format!("{base}/probe/readme.md");
        let res = client.check_connectivity_with_fallback(
            &target_url,
            &fallback_url,
            &MirrorRequestOptions::default(),
        );
        handle.join().unwrap();

        assert_eq!(res.status, ConnectivityCheckStatus::NetworkUnreachable);
        assert!(!res.is_network_reachable());
        assert!(!res.is_manifest_not_found());
        assert_eq!(res.primary_status_code, Some(404));
        assert_eq!(res.fallback_status_code, Some(503));
        assert!(res.primary_error.is_some());
        assert!(res.fallback_error.is_some());
        assert!(res.latency_ms.is_none());
        let summary = res.diagnostic_summary();
        assert!(
            summary.contains("unreachable") && summary.contains("fallback probe failed"),
            "unexpected summary: {summary}"
        );
    }

    #[test]
    fn check_connectivity_with_fallback_reports_unreachable_on_network_error() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        // 绑定后立即释放端口，确定性触发本地连接拒绝
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let target_url = format!("http://127.0.0.1:{closed_port}/update-manifest.json");
        let fallback_url = format!("http://127.0.0.1:{closed_port}/probe/readme.md");

        let res = client.check_connectivity_with_fallback(
            &target_url,
            &fallback_url,
            &MirrorRequestOptions::default(),
        );
        assert_eq!(res.status, ConnectivityCheckStatus::NetworkUnreachable);
        assert!(!res.is_network_reachable());
        assert!(!res.is_manifest_not_found());
        assert_eq!(res.primary_status_code, None);
        assert!(res.primary_error.is_some());
        assert!(res.fallback_url.is_none());
        assert!(res.latency_ms.is_none());
        let summary = res.diagnostic_summary();
        assert!(
            summary.contains("network or TLS unreachable"),
            "unexpected summary: {summary}"
        );
    }

    #[allow(clippy::type_complexity)]
    fn spawn_concurrent_range_server(
        payload: Vec<u8>,
        support_range: bool,
        per_request_delay: Duration,
    ) -> (
        String,
        Arc<AtomicBool>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let max_clone = Arc::clone(&max_in_flight);
        let seen_ranges = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_ranges);
        let payload = Arc::new(payload);

        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_clone.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let payload = Arc::clone(&payload);
                        let in_flight = Arc::clone(&in_flight);
                        let max_clone = Arc::clone(&max_clone);
                        let seen_clone = Arc::clone(&seen_clone);
                        workers.push(std::thread::spawn(move || {
                            let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                            max_clone.fetch_max(cur, Ordering::SeqCst);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req_str = String::from_utf8_lossy(&buf[..n]);
                            let mut range_hdr: Option<String> = None;
                            for line in req_str.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("range")
                                {
                                    range_hdr = Some(v.trim().to_string());
                                }
                            }
                            if let Some(ref rh) = range_hdr {
                                seen_clone.lock().unwrap().push(rh.clone());
                            }
                            if !per_request_delay.is_zero() {
                                std::thread::sleep(per_request_delay);
                            }
                            let total = payload.len();
                            if support_range
                                && let Some(ref rh) = range_hdr
                                && let Some(spec) = rh.strip_prefix("bytes=")
                                && let Some((s_str, e_str)) = spec.split_once('-')
                                && let Ok(start) = s_str.parse::<usize>()
                            {
                                let end = if e_str.is_empty() {
                                    total.saturating_sub(1)
                                } else {
                                    e_str.parse::<usize>().unwrap_or(total.saturating_sub(1))
                                }
                                .min(total.saturating_sub(1));
                                let slice = &payload[start..=end];
                                let header = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    slice.len()
                                );
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(slice);
                            } else {
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(&payload);
                            }
                            let _ = stream.flush();
                            in_flight.fetch_sub(1, Ordering::SeqCst);
                        }));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        (
            format!("http://{addr}"),
            stop,
            max_in_flight,
            seen_ranges,
            handle,
        )
    }

    #[test]
    fn chunked_multithreaded_download_parallel_ranges_and_sha256_pass() {
        let payload: Vec<u8> = (0..128 * 1024)
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let expected_sha = sha256_hex(&payload);
        let (base, stop, max_in_flight, seen_ranges, handle) =
            spawn_concurrent_range_server(payload.clone(), true, Duration::from_millis(40));

        let dir = unique_temp_dir("chunked-parallel");
        let dest = dir.join("big.bin");
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        let mut req = ResumableDownloadRequest::public_read_only(dest.clone())
            .with_max_connections(4)
            .with_min_chunked_bytes(16 * 1024);
        req.expected_total_bytes = Some(payload.len() as u64);
        req.expected_sha256 = Some(expected_sha.clone());

        let mut last_reported = 0u64;
        let mut cb = |done: u64, total: Option<u64>, _: Option<&str>| {
            assert_eq!(total, Some(payload.len() as u64));
            last_reported = last_reported.max(done);
        };

        let resp = client
            .download_to_file_resumable(&format!("{base}/big.bin"), &req, Some(&mut cb))
            .unwrap();

        stop.store(true, Ordering::Release);
        handle.join().unwrap();

        assert_eq!(resp.sha256, expected_sha);
        assert_eq!(resp.total_bytes, payload.len() as u64);
        assert_eq!(last_reported, payload.len() as u64);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert!(!part_file_path(&dest).exists());
        assert!(!part_meta_path(&dest).exists());
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 2,
            "expected parallel range requests, max_in_flight={}",
            max_in_flight.load(Ordering::SeqCst)
        );
        // 1 probe (bytes=0-0) + 4 parallel chunk ranges
        assert!(seen_ranges.lock().unwrap().len() >= 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_multithreaded_download_resumes_only_incomplete_chunks() {
        let payload: Vec<u8> = (0..64 * 1024).map(|i| ((i * 17 + 3) % 251) as u8).collect();
        let expected_sha = sha256_hex(&payload);
        let (base, stop, _max_in_flight, seen_ranges, handle) =
            spawn_concurrent_range_server(payload.clone(), true, Duration::from_millis(5));

        let dir = unique_temp_dir("chunked-resume");
        let dest = dir.join("resume.bin");
        let part = part_file_path(&dest);
        let meta_path = part_meta_path(&dest);

        // 模拟上次暂停时前 2 个分片已完成、第 3 个分片完成一半、第 4 个分片未开始
        let total = payload.len() as u64;
        let mut chunks = build_equal_chunks(total, 4);
        chunks[0].downloaded = chunks[0].len();
        chunks[1].downloaded = chunks[1].len();
        chunks[2].downloaded = chunks[2].len() / 2;
        chunks[3].downloaded = 0;

        let mut partial_buf = vec![0u8; payload.len()];
        let c0_end = chunks[0].end as usize;
        let c1_end = chunks[1].end as usize;
        let c2_start = chunks[2].start as usize;
        let c2_mid = c2_start + chunks[2].downloaded as usize;
        partial_buf[..=c0_end].copy_from_slice(&payload[..=c0_end]);
        partial_buf[(c0_end + 1)..=c1_end].copy_from_slice(&payload[(c0_end + 1)..=c1_end]);
        partial_buf[c2_start..c2_mid].copy_from_slice(&payload[c2_start..c2_mid]);
        fs::write(&part, &partial_buf).unwrap();

        let url = format!("{base}/resume.bin");
        let seed_meta = ResumablePartMeta {
            origin_url: url.clone(),
            etag: None,
            strong_etag: None,
            last_modified: None,
            total_bytes: Some(total),
            expected_sha256: Some(expected_sha.clone()),
            version: Some(String::from("2.0.0")),
            last_mirror_id: None,
            last_source_url: Some(url.clone()),
            final_url: None,
            chunks,
        };
        persist_part_meta(&meta_path, &seed_meta).unwrap();

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let mut req = ResumableDownloadRequest::public_read_only(dest.clone())
            .with_max_connections(4)
            .with_min_chunked_bytes(16 * 1024);
        req.expected_total_bytes = Some(total);
        req.expected_sha256 = Some(expected_sha.clone());
        req.version = Some(String::from("2.0.0"));

        let resp = client.download_to_file_resumable(&url, &req, None).unwrap();

        stop.store(true, Ordering::Release);
        handle.join().unwrap();

        assert!(resp.resumed_from_part);
        assert_eq!(resp.sha256, expected_sha);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        // 仅请求了未完成的 2 个分片（未重复下载前 2 个已完成分片）
        let ranges = seen_ranges.lock().unwrap();
        assert_eq!(
            ranges.len(),
            2,
            "only the 2 incomplete chunks should be requested, got {ranges:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_download_falls_back_to_single_stream_when_server_returns_200() {
        let payload: Vec<u8> = (0..48 * 1024).map(|i| ((i * 13 + 5) % 251) as u8).collect();
        let expected_sha = sha256_hex(&payload);
        let (base, stop, _max_in_flight, _seen_ranges, handle) =
            spawn_concurrent_range_server(payload.clone(), false, Duration::ZERO);

        let dir = unique_temp_dir("chunked-fallback-200");
        let dest = dir.join("no-range.bin");
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();

        let mut req = ResumableDownloadRequest::public_read_only(dest.clone())
            .with_max_connections(4)
            .with_min_chunked_bytes(16 * 1024);
        req.expected_total_bytes = Some(payload.len() as u64);
        req.expected_sha256 = Some(expected_sha.clone());

        let resp = client
            .download_to_file_resumable(&format!("{base}/no-range.bin"), &req, None)
            .unwrap();

        stop.store(true, Ordering::Release);
        handle.join().unwrap();

        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.sha256, expected_sha);
        assert_eq!(fs::read(&dest).unwrap(), payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn region_and_proxy_routing_orders_origin_vs_builtin_mirrors_and_respects_modes() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        let origin =
            Url::parse("https://github.com/org/repo/releases/download/v1.0.0/app.zip").unwrap();

        // 1. Auto + Global + 无代理 -> 原站优先，失败时允许回退内置镜像
        let global_client = MirrorHttpClient::new(profile.clone(), "unbound-updater-test/0.1")
            .unwrap()
            .with_region_hint(LocalRegionHint::Global)
            .with_system_proxy_active(false);
        let global_cands = global_client.build_ordered_candidates(&origin, true);
        assert!(global_cands[0].rule_id.is_none());
        assert!(global_cands[0].allow_fallback);
        assert_eq!(global_cands.len(), 8); // origin + 7 builtins

        // 2. Auto + ChinaMainland + 无代理 -> 内置镜像优先（HK Direct 第一），原站兜底
        let cn_client = MirrorHttpClient::new(profile.clone(), "unbound-updater-test/0.1")
            .unwrap()
            .with_region_hint(LocalRegionHint::ChinaMainland)
            .with_system_proxy_active(false);
        let cn_cands = cn_client.build_ordered_candidates(&origin, true);
        assert_eq!(
            cn_cands[0].rule_id.as_deref(),
            Some("builtin-github-gh-proxy-hk")
        );
        assert!(cn_cands.last().unwrap().rule_id.is_none());

        // 3. Auto + ChinaMainland + 系统代理活跃 -> 原站优先（走代理），内置镜像兜底
        let mut auto_proxy_profile = profile.clone();
        auto_proxy_profile.proxy.mode = ProxyMode::Auto;
        let cn_proxy_client = MirrorHttpClient::new(auto_proxy_profile, "unbound-updater-test/0.1")
            .unwrap()
            .with_region_hint(LocalRegionHint::ChinaMainland)
            .with_system_proxy_active(true);
        let cn_proxy_cands = cn_proxy_client.build_ordered_candidates(&origin, true);
        assert!(cn_proxy_cands[0].rule_id.is_none());
        assert!(cn_proxy_cands[0].allow_fallback);

        // 4. DirectOnly -> 仅原站，不走任何镜像
        let mut direct_profile = profile.clone();
        direct_profile.mirror_routing_mode = MirrorRoutingMode::DirectOnly;
        let direct_client = MirrorHttpClient::new(direct_profile, "unbound-updater-test/0.1")
            .unwrap()
            .with_region_hint(LocalRegionHint::ChinaMainland)
            .with_system_proxy_active(false);
        let direct_cands = direct_client.build_ordered_candidates(&origin, true);
        assert_eq!(direct_cands.len(), 1);
        assert!(direct_cands[0].rule_id.is_none());

        // 5. MirrorFirst + Global -> 仍然镜像优先
        let mut mf_profile = profile;
        mf_profile.mirror_routing_mode = MirrorRoutingMode::MirrorFirst;
        let mf_client = MirrorHttpClient::new(mf_profile, "unbound-updater-test/0.1")
            .unwrap()
            .with_region_hint(LocalRegionHint::Global)
            .with_system_proxy_active(false);
        let mf_cands = mf_client.build_ordered_candidates(&origin, true);
        assert_eq!(
            mf_cands[0].rule_id.as_deref(),
            Some("builtin-github-gh-proxy-hk")
        );
    }

    fn spawn_test_range_server(
        expected_reqs: usize,
        delay: Duration,
        payload: Vec<u8>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for _ in 0..expected_reqs {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&req_buf[..n]);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let range_line = req_text
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"));
                if let Some(rl) = range_line
                    && let Some((_, val)) = rl.split_once(':')
                    && let Some(bytes_spec) = val.trim().strip_prefix("bytes=")
                {
                    let total = payload.len();
                    let (start_s, end_s) = bytes_spec.split_once('-').unwrap_or(("0", ""));
                    let start = start_s.trim().parse::<usize>().unwrap_or(0).min(total);
                    let end = if end_s.trim().is_empty() {
                        total.saturating_sub(1)
                    } else {
                        end_s
                            .trim()
                            .parse::<usize>()
                            .unwrap_or(total.saturating_sub(1))
                            .min(total.saturating_sub(1))
                    };
                    let slice = &payload[start..=end];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(slice);
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload);
                }
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn concurrent_race_probe_selects_faster_range_mirror_and_caches_order() {
        let payload = vec![b'R'; 128 * 1024];

        // 原站延迟 450ms（超过 400ms 直连快速阈值）
        let (origin_base, origin_handle) =
            spawn_test_range_server(1, Duration::from_millis(450), payload.clone());
        // 慢镜像延迟 300ms
        let (slow_base, slow_handle) =
            spawn_test_range_server(1, Duration::from_millis(300), payload.clone());
        // 快镜像无延迟（1 次竞速 + 1 次实际下载）
        let (fast_base, fast_handle) = spawn_test_range_server(2, Duration::ZERO, payload.clone());

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![
            UrlMirrorRule {
                id: String::from("slow-mirror"),
                name: String::from("Slow Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("127.0.0.1")],
                target: slow_base,
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("fast-mirror"),
                name: String::from("Fast Mirror"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("127.0.0.1")],
                target: fast_base,
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        ];

        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1").unwrap();
        let origin_url = Url::parse(&format!("{origin_base}/release.bin")).unwrap();

        let measurements = client.race_candidates_for_url(&origin_url, true);
        assert_eq!(measurements.len(), 3);
        assert!(measurements.iter().all(|m| m.reachable && m.supports_range));

        // 竞速后，原本 priority=20 的 fast-mirror 应自动升至第 1 位
        let ordered = client.build_ordered_candidates(&origin_url, true);
        assert_eq!(ordered[0].rule_id.as_deref(), Some("fast-mirror"));

        // 发起实际 GET 请求应直接命中 fast-mirror
        let resp = client
            .get_bytes(
                origin_url.as_str(),
                &MirrorRequestOptions::public_read_only(),
                None,
            )
            .unwrap();
        assert_eq!(resp.active_mirror_name.as_deref(), Some("Fast Mirror"));
        assert_eq!(resp.bytes.len(), payload.len());

        let _ = fast_handle.join();
        let _ = slow_handle.join();
        let _ = origin_handle.join();
    }

    #[test]
    fn low_speed_circuit_breaker_fails_over_to_fast_fallback_without_corrupting_file() {
        let payload: Vec<u8> = (0..(128 * 1024))
            .map(|i| ((i * 29 + 11) % 251) as u8)
            .collect();
        let expected_sha = sha256_hex(&payload);

        // 极慢主镜像：每次只发 1 KiB 后休眠 120ms（~8 KB/s），触发低速熔断
        let slow_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let slow_payload = payload.clone();
        let slow_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = slow_listener.accept() {
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slow_payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                for chunk in slow_payload.chunks(1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                    thread::sleep(Duration::from_millis(120));
                }
            }
        });

        // 快速原站：支持 206 Range 断点续传
        let (origin_base, origin_handle) =
            spawn_test_range_server(1, Duration::ZERO, payload.clone());

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![UrlMirrorRule {
            id: String::from("throttled-mirror"),
            name: String::from("Throttled Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("127.0.0.1")],
            target: format!("http://{slow_addr}"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        }];

        // 设置低速熔断：低于 500 KiB/s 持续 150ms 即切走
        let client = MirrorHttpClient::new(profile, "unbound-updater-test/0.1")
            .unwrap()
            .with_low_speed_breaker(500 * 1024, Duration::from_millis(150));

        let dir = unique_temp_dir("low-speed-failover");
        let dest = dir.join("artifact.bin");
        let mut req = ResumableDownloadRequest::public_read_only(dest).with_max_connections(1);
        req.expected_sha256 = Some(expected_sha.clone());
        req.retry_policy.max_retries = 0;

        let resp = client
            .download_to_file_resumable(&format!("{origin_base}/artifact.bin"), &req, None)
            .unwrap();
        assert_eq!(resp.sha256, expected_sha);
        assert_eq!(resp.total_bytes, payload.len() as u64);
        assert!(
            resp.active_mirror_name.is_none(),
            "should have failed over to fast origin"
        );
        // 慢镜像应已被健康追踪器降权
        assert_eq!(
            client
                .health_tracker()
                .lock()
                .unwrap()
                .health_tier("throttled-mirror"),
            crate::network::mirror::MirrorHealthTier::Demoted
        );

        let _ = origin_handle.join();
        let _ = slow_handle.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_http_user_agent_normalizes_non_ascii_and_preserves_ascii() {
        assert_eq!(sanitize_http_user_agent("Dunting/0.1.67"), "Dunting/0.1.67");
        assert_eq!(sanitize_http_user_agent("Chahu/0.1.0"), "Chahu/0.1.0");
        assert_eq!(
            sanitize_http_user_agent("茶壶渲染调试器/0.1.0"),
            "unbound-updater/0.1.0"
        );
        assert_eq!(
            sanitize_http_user_agent("茶壶渲染调试器"),
            "unbound-updater"
        );
        assert_eq!(
            sanitize_http_user_agent("Chahu 茶壶/0.1.13"),
            "Chahu/0.1.13"
        );
        assert_eq!(sanitize_http_user_agent("/0.1.0"), "unbound-updater/0.1.0");
        assert_eq!(sanitize_http_user_agent("   "), "unbound-updater");
    }

    #[test]
    fn mirror_http_client_sanitizes_non_ascii_user_agent_on_wire_and_rejects_control_chars() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;

        // 控制字符注入必须继续被拒绝
        let err = MirrorHttpClient::new(profile.clone(), "bad\r\nInjected: 1")
            .expect_err("control characters in User-Agent must be rejected");
        assert!(matches!(err, UpdaterError::InvalidConfig(_)));

        // 非 ASCII 应用名必须在真实 HTTP 请求中降级为合法纯 ASCII User-Agent
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let ua_line = req
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("user-agent:"))
                .unwrap_or("")
                .to_owned();
            let is_strict_ascii = ua_line.is_ascii()
                && ua_line
                    .to_ascii_lowercase()
                    .contains("unbound-updater/0.1.0");
            let response = if is_strict_ascii {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            } else {
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad"
            };
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            ua_line
        });

        let client = MirrorHttpClient::new(profile, "茶壶渲染调试器/0.1.0").unwrap();
        assert_eq!(client.user_agent(), "unbound-updater/0.1.0");
        let resp = client
            .get_bytes(
                &format!("http://{addr}/update-manifest-windows-x64.json"),
                &MirrorRequestOptions::public_read_only(),
                None,
            )
            .unwrap();
        assert_eq!(resp.bytes, b"ok");
        let observed_ua = handle.join().unwrap();
        assert!(
            observed_ua.is_ascii()
                && observed_ua
                    .to_ascii_lowercase()
                    .contains("unbound-updater/0.1.0"),
            "unexpected wire User-Agent: {observed_ua}"
        );
    }

    #[test]
    fn execute_get_raced_returns_fast_mirror_when_origin_stalls_and_falls_back_to_origin_when_mirror_fails()
     {
        // 场景 1：origin 卡顿 2s，快速镜像立即返回 200 -> 竞速应在 <600ms 内直接胜出
        let slow_origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_origin_addr = slow_origin.local_addr().unwrap();
        let _slow_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = slow_origin.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                thread::sleep(Duration::from_secs(2));
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"from\":\"origin\"}",
                );
            }
        });

        let fast_mirror = TcpListener::bind("127.0.0.1:0").unwrap();
        let fast_mirror_addr = fast_mirror.local_addr().unwrap();
        let fast_handle = thread::spawn(move || {
            let (mut stream, _) = fast_mirror.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"from":"mirror"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Direct;
        profile.mirror_rules = vec![UrlMirrorRule {
            id: String::from("test-fast-mirror"),
            name: String::from("Test Fast Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("127.0.0.1")],
            target: format!("http://{fast_mirror_addr}"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        }];
        let client = MirrorHttpClient::new(profile, "UnboundTest/1.0").unwrap();
        let opts = MirrorRequestOptions::discovery_read_only(ExpectedContentKind::Json);
        assert!(opts.race_candidates);

        let started = Instant::now();
        let resp = client
            .get_bytes(
                &format!("http://{slow_origin_addr}/releases.json"),
                &opts,
                None,
            )
            .expect("fast mirror should win race immediately");
        let elapsed = started.elapsed();
        assert_eq!(resp.bytes, br#"{"from":"mirror"}"#);
        assert_eq!(resp.active_mirror_name.as_deref(), Some("Test Fast Mirror"));
        assert!(
            elapsed < Duration::from_millis(800),
            "raced GET should not wait for 2s slow origin, took {elapsed:?}"
        );
        fast_handle.join().unwrap();

        // 场景 2：镜像返回 503，而 origin 正常返回 200 -> 竞速中 origin 立即胜出
        let ok_origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok_origin_addr = ok_origin.local_addr().unwrap();
        let ok_origin_handle = thread::spawn(move || {
            let (mut stream, _) = ok_origin.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"from":"origin"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let broken_mirror = TcpListener::bind("127.0.0.1:0").unwrap();
        let broken_mirror_addr = broken_mirror.local_addr().unwrap();
        let _broken_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = broken_mirror.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr",
                );
            }
        });

        let mut profile2 = SharedNetworkProfile::default();
        profile2.proxy.mode = ProxyMode::Direct;
        profile2.mirror_rules = vec![UrlMirrorRule {
            id: String::from("test-broken-mirror"),
            name: String::from("Test Broken Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("127.0.0.1")],
            target: format!("http://{broken_mirror_addr}"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        }];
        let client2 = MirrorHttpClient::new(profile2, "UnboundTest/1.0").unwrap();
        let resp2 = client2
            .get_bytes(
                &format!("http://{ok_origin_addr}/releases.json"),
                &opts,
                None,
            )
            .expect("origin should win race when mirror returns 503");
        assert_eq!(resp2.bytes, br#"{"from":"origin"}"#);
        assert_eq!(resp2.active_mirror_name, None);
        ok_origin_handle.join().unwrap();
    }

    #[test]
    fn redirect_validation_blocks_ssrf_to_non_public_targets_and_embedded_creds() {
        let public_origin = Url::parse("https://github.com/unbound-ui/unbound-updater").unwrap();

        // 公网到公网 HTTPS 正常放行
        let public_cdn = Url::parse("https://objects.githubusercontent.com/pkg.zip").unwrap();
        assert!(validate_redirect_target(&public_origin, &public_cdn).is_ok());

        // 公网重定向至回环、私网、链路本地/云元数据、IPv4 映射 IPv6 与嵌密凭据均须拦截
        for blocked in [
            "https://127.0.0.1/admin",
            "https://[::1]/admin",
            "https://localhost/admin",
            "https://sub.localhost/admin",
            "https://169.254.169.254/latest/meta-data/",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://10.0.0.1/internal",
            "https://192.168.1.1/router",
            "https://172.16.0.5/private",
            "https://100.64.0.1/cgnat",
            "https://[::ffff:127.0.0.1]/mapped",
            "https://[fe80::1]/link-local",
            "https://[fc00::1]/ula",
            "https://user:pass@objects.githubusercontent.com/pkg.zip",
        ] {
            let target = Url::parse(blocked).unwrap();
            let err = validate_redirect_target(&public_origin, &target).unwrap_err();
            assert!(
                matches!(err, UpdaterError::InvalidUrl(_)),
                "expected InvalidUrl for `{blocked}`, got {err:?}"
            );
        }

        // 本地回环测试服务之间的重定向保持兼容
        let local_a = Url::parse("http://127.0.0.1:8080/a").unwrap();
        let local_b = Url::parse("http://127.0.0.1:8081/b").unwrap();
        assert!(validate_redirect_target(&local_a, &local_b).is_ok());

        // 初始 URL 非 http/https 协议必须被拦截
        let file_url = Url::parse("file:///etc/passwd").unwrap();
        assert!(matches!(
            validate_origin_url(&file_url),
            Err(UpdaterError::InvalidUrl(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resumable_download_and_atomic_replace_refuse_symlinks() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "unbound_transport_symlink_guard_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let outside = root.join("outside.bin");
        fs::write(&outside, b"protected").unwrap();
        let symlink_dest = root.join("dest.bin");
        symlink(&outside, &symlink_dest).unwrap();

        let src = root.join("src.part");
        fs::write(&src, b"new-data").unwrap();
        let err = atomic_replace_file(&src, &symlink_dest).unwrap_err();
        assert!(
            matches!(err, UpdaterError::InvalidConfig(_)),
            "expected InvalidConfig for symlink dest, got {err:?}"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"protected");

        let _ = fs::remove_dir_all(&root);
    }
}
