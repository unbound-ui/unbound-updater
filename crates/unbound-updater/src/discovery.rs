//! GitHub Releases 双通道（Stable / Preview）发现与目标平台资产就绪校验模块。
//!
//! 通过 [`MirrorHttpClient`] 查询 `https://api.github.com/repos/{repo}/releases?per_page=20`：
//! - 严格禁用下载镜像重写（`allow_mirror = false`），确保 `api.github.com` 仅走直连或用户代理，
//!   绝不误走 `github.com` 下载镜像；
//! - 内置 `ETag` / `If-None-Match` 缓存（`HTTP 304 Not Modified` 直接复用已解析列表），
//!   显著降低未认证 GitHub REST API 限流风险；
//! - 按 [`ReleaseChannel`]（`Stable` / `Preview`）过滤 `draft == false` 且真实包含
//!   `update-manifest-{target_platform}.json` 资产的最高版本；若最新发布的当前平台资产仍在编译，
//!   自动跳过并检查更早版本，若无更高且资产就绪的版本则静默返回 `Ok(None)`（绝不报错）。

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

use reqwest::header::{ACCEPT, HeaderName, HeaderValue, IF_NONE_MATCH};
use unbound_updater_core::{
    ReleaseChannel, ReleaseMetadata, SemVer, UpdateError, VersionPolicy, parse_github_releases_json,
};

use crate::error::{UpdaterError, UpdaterResult};
use crate::network::transport::{MirrorHttpClient, MirrorRequestOptions};

/// GitHub Releases API 单页拉取数量上限。
pub const GITHUB_RELEASES_API_PER_PAGE: usize = 20;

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
    }))
}

/// 通过 [`MirrorHttpClient`] 查询 GitHub Releases API（使用进程级 `ETag` 缓存）并筛选资产就绪的最高版本。
///
/// `api.github.com` 严格禁用下载镜像重写（`allow_mirror = false`），仅走直连或用户代理；
/// 拿到目标 Tag 后返回的 `asset_base_url`（`https://github.com/{repo}/releases/download/{tag}`）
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
    // 严格禁止对 GitHub API 启用 github.com 下载镜像重写
    let mut opts = MirrorRequestOptions {
        allow_mirror: false,
        cancel_flag,
        ..MirrorRequestOptions::default()
    };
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

    let resp = match client.get_bytes(api_url, &opts, None) {
        Ok(resp) => resp,
        // 仓库尚无 Release 或接口返回 404 时静默视为无可用更新
        Err(err) if err.is_not_found() => return Ok(None),
        Err(err) => return Err(err),
    };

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
