//! 多途径弹性发现、防冻结高水位线、精确 404 语义与安全禁回退集成测试（零外网依赖）。

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signer, SigningKey};
use unbound_updater::core::{
    CHANNEL_INDEX_SCHEMA_VERSION, ChannelEntry, ChannelIndex, ChannelPlatformAsset, ManifestFile,
    SemVer, UpdateError, UpdateManifest,
};
use unbound_updater::{
    ArtifactFetcher, DiscoveredRelease, DiscoveryHighWaterStore, DiscoverySource,
    DownloadChunkCallback, Ed25519ManifestVerifier, FullPackageFallback, HttpDownloadResponse,
    IncrementalUpdateRequest, MirrorHttpClient, MultiSourceDiscoveryOptions, ReleaseChannel,
    ReleaseDiscoveryCache, SharedNetworkProfile, UpdateCoordinator, UpdaterError, UpdaterResult,
    discover_github_release_from_api_url, discover_release_multi_source_with_cache,
    resolve_configured_release_key,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "unbound-updater-resilient-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn make_signed_channel_index(
    signing_key: &SigningKey,
    repo: &str,
    sequence: u64,
    version: &str,
    platform: Option<(&str, &str)>,
) -> String {
    let mut assets = BTreeMap::new();
    if let Some((plat, manifest_url)) = platform {
        assets.insert(
            plat.to_string(),
            ChannelPlatformAsset {
                platform: plat.to_string(),
                manifest_url: manifest_url.to_string(),
                manifest_sha256: None,
                manifest_size: None,
                asset_base_url: None,
            },
        );
    }
    let mut channels = BTreeMap::new();
    channels.insert(
        String::from("stable"),
        ChannelEntry {
            channel: ReleaseChannel::Stable,
            tag: format!("v{version}"),
            version: version.to_string(),
            prerelease: false,
            published_at: Some(String::from("2026-12-21T00:00:00Z")),
            release_url: Some(format!("https://github.com/{repo}/releases/tag/v{version}")),
            assets,
        },
    );
    let mut index = ChannelIndex {
        schema_version: CHANNEL_INDEX_SCHEMA_VERSION,
        repo: repo.to_string(),
        sequence,
        generated_at: String::from("2026-12-21T00:00:00Z"),
        channels,
        signature_ed25519_hex: None,
    };
    let payload = index.canonical_signing_bytes();
    let sig_hex = encode_hex_lower(&signing_key.sign(&payload).to_bytes());
    index.signature_ed25519_hex = Some(sig_hex);
    index.to_json_pretty()
}

fn make_signed_manifest_json(
    signing_key: &SigningKey,
    version: &str,
    channel: &str,
    platform: &str,
) -> String {
    let mut manifest = UpdateManifest {
        schema_version: 1,
        version: version.to_string(),
        channel: channel.to_string(),
        platform: platform.to_string(),
        published_at: String::from("2026-12-21T00:00:00Z"),
        full_package: None,
        components: Vec::new(),
        files: vec![ManifestFile {
            path: String::from("app.bin"),
            sha256: "a".repeat(64),
            size: 1024,
            executable: true,
            component: String::from("app"),
            archive_url: String::from("http://127.0.0.1/app.pjlz"),
            archive_sha256: "b".repeat(64),
            archive_size: 512,
            compression: String::from("lz"),
        }],
        deltas: Vec::new(),
        removed_files: Vec::new(),
        min_launcher_version: None,
        release_notes: None,
        signature_ed25519_hex: None,
    };
    let payload = manifest.canonical_signing_bytes();
    manifest.signature_ed25519_hex = Some(encode_hex_lower(&signing_key.sign(&payload).to_bytes()));
    manifest.to_json_pretty()
}

fn spawn_single_response_server(
    status_line: &'static str,
    content_type: &'static str,
    body: String,
    delay: Duration,
    etag: Option<&'static str>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf);
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let etag_header = etag
                .map(|val| format!("ETag: {val}\r\n"))
                .unwrap_or_default();
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\n{etag_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}/endpoint")
}

fn test_client() -> MirrorHttpClient {
    MirrorHttpClient::new(SharedNetworkProfile::default(), "unbound-updater-test")
        .expect("build loopback client")
}

#[test]
fn multi_source_discovery_picks_highest_sequence_and_blocks_replay() {
    let root = unique_temp_dir("arbitration-replay");
    let store = Arc::new(DiscoveryHighWaterStore::in_updates_dir(&root));
    let signing_key = SigningKey::from_bytes(&[0x55u8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    let stale_body = make_signed_channel_index(
        &signing_key,
        "unbound-ui/demo-app",
        5,
        "1.2.0",
        Some(("linux-x64", "http://127.0.0.1/v1.2.0/manifest.json")),
    );
    let fresh_body = make_signed_channel_index(
        &signing_key,
        "unbound-ui/demo-app",
        6,
        "1.3.0",
        Some(("linux-x64", "http://127.0.0.1/v1.3.0/manifest.json")),
    );

    let stale_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        stale_body.clone(),
        Duration::ZERO,
        None,
    );
    let fresh_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        fresh_body,
        Duration::from_millis(40),
        None,
    );

    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();
    let mut opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("1.0.0")),
    );
    opts.channel_index_urls = vec![stale_url];
    opts.default_channel_index_url_override = Some(fresh_url);
    opts.signature_verifier = Some(Arc::clone(&verifier) as _);
    opts.high_water_store = Some(Arc::clone(&store));
    opts.aggregation_window = Duration::from_millis(250);

    let discovered = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect("multi-source discovery succeeds")
        .expect("update found");
    assert_eq!(discovered.source, DiscoverySource::ChannelIndex);
    assert_eq!(discovered.index_sequence, Some(6));
    assert_eq!(discovered.tag, "v1.3.0");
    assert_eq!(
        store.get("unbound-ui/demo-app").expect("read high water"),
        Some(6)
    );

    // 同一仓库回放陈旧合法签名索引（sequence=5 < 高水位 6）必须被拒绝
    let replay_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        stale_body.clone(),
        Duration::ZERO,
        None,
    );
    let replay_default_404 = spawn_single_response_server(
        "404 Not Found",
        "text/plain",
        String::from("Not Found"),
        Duration::ZERO,
        None,
    );
    opts.channel_index_urls = vec![replay_url];
    opts.default_channel_index_url_override = Some(replay_default_404);
    let replay_err = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect_err("stale replay must be rejected");
    assert!(matches!(
        replay_err,
        UpdaterError::CoreUpdate(UpdateError::Signature(_))
    ));

    // 不同仓库高水位严格隔离，不受 demo-app 高水位 6 影响
    let other_body = make_signed_channel_index(
        &signing_key,
        "unbound-ui/other-app",
        1,
        "1.1.0",
        Some(("linux-x64", "http://127.0.0.1/other/manifest.json")),
    );
    let other_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        other_body,
        Duration::ZERO,
        None,
    );
    let other_404 = spawn_single_response_server(
        "404 Not Found",
        "text/plain",
        String::from("Not Found"),
        Duration::ZERO,
        None,
    );
    let mut other_opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/other-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("1.0.0")),
    );
    other_opts.channel_index_urls = vec![other_url];
    other_opts.default_channel_index_url_override = Some(other_404);
    other_opts.signature_verifier = Some(Arc::clone(&verifier) as _);
    other_opts.high_water_store = Some(Arc::clone(&store));
    let other_res = discover_release_multi_source_with_cache(&client, &other_opts, &cache)
        .expect("isolated repo succeeds")
        .expect("other update found");
    assert_eq!(other_res.index_sequence, Some(1));

    // 显式维护重置单仓库高水位后，允许重新接收较低序号
    assert!(store.reset_repo("unbound-ui/demo-app").expect("reset repo"));
    let after_reset_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        stale_body,
        Duration::ZERO,
        None,
    );
    let after_reset_404 = spawn_single_response_server(
        "404 Not Found",
        "text/plain",
        String::from("Not Found"),
        Duration::ZERO,
        None,
    );
    opts.channel_index_urls = vec![after_reset_url];
    opts.default_channel_index_url_override = Some(after_reset_404);
    let reset_res = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect("after explicit reset succeeds")
        .expect("stale index accepted post reset");
    assert_eq!(reset_res.index_sequence, Some(5));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stable_falls_back_to_signed_latest_manifest_when_indices_fail() {
    let signing_key = SigningKey::from_bytes(&[0x66u8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    let index_404 = spawn_single_response_server(
        "404 Not Found",
        "text/plain",
        String::from("Not Found"),
        Duration::ZERO,
        None,
    );
    let latest_manifest_body =
        make_signed_manifest_json(&signing_key, "2.4.0", "stable", "linux-x64");
    let latest_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        latest_manifest_body,
        Duration::ZERO,
        None,
    );

    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();
    let mut opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    opts.default_channel_index_url_override = Some(index_404);
    opts.latest_manifest_url_override = Some(latest_url.clone());
    opts.signature_verifier = Some(verifier);

    let discovered = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect("latest manifest fallback succeeds")
        .expect("update found");
    assert_eq!(discovered.source, DiscoverySource::LatestPlatformManifest);
    assert_eq!(discovered.tag, "v2.4.0");
    assert_eq!(discovered.manifest_url, latest_url);
}

#[test]
fn channel_index_missing_platform_returns_up_to_date_while_endpoint_404_errors() {
    let signing_key = SigningKey::from_bytes(&[0x77u8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    // 发版窗口期：索引已确认 v3.0.0 存在，但 linux-x64 清单尚未上传 -> 静默返回 Ok(None)
    let window_body = make_signed_channel_index(
        &signing_key,
        "unbound-ui/demo-app",
        10,
        "3.0.0",
        Some(("windows-x64", "http://127.0.0.1/v3.0.0/win.json")),
    );
    let window_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        window_body,
        Duration::ZERO,
        None,
    );

    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();
    let mut opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    opts.default_channel_index_url_override = Some(window_url);
    opts.signature_verifier = Some(verifier);

    let window_res = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect("release build window must not error");
    assert!(window_res.is_none());

    // 发现端点自身 404 -> 显式返回结构化 404 错误（非 Ok(None)）
    let api_404_url = spawn_single_response_server(
        "404 Not Found",
        "application/json",
        String::from(r#"{"message":"Not Found"}"#),
        Duration::ZERO,
        None,
    );
    let err = discover_github_release_from_api_url(
        &client,
        &api_404_url,
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some("1.0.0"),
        &cache,
        None,
    )
    .expect_err("endpoint 404 must error");
    assert!(err.is_not_found());
    assert!(!err.is_network_related());
    assert_eq!(err.http_status_code(), Some(404));
}

#[test]
fn hijack_and_invalid_json_never_poison_etag_cache() {
    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();

    let html_url = spawn_single_response_server(
        "200 OK",
        "text/html; charset=utf-8",
        String::from("<html><body>captive portal login</body></html>"),
        Duration::ZERO,
        Some("\"poison-etag-1\""),
    );
    let hijack_err = discover_github_release_from_api_url(
        &client,
        &html_url,
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some("1.0.0"),
        &cache,
        None,
    )
    .expect_err("HTML response must fail as SuspectedHijack");
    assert!(hijack_err.is_suspected_hijack());
    assert!(cache.is_empty(), "HTML hijack must not be cached");

    let bad_json_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        String::from(r#"{"message":"unexpected error object"}"#),
        Duration::ZERO,
        Some("\"poison-etag-2\""),
    );
    let bad_err = discover_github_release_from_api_url(
        &client,
        &bad_json_url,
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some("1.0.0"),
        &cache,
        None,
    )
    .expect_err("invalid releases JSON must fail explicitly");
    assert!(matches!(
        bad_err,
        UpdaterError::CoreUpdate(UpdateError::InvalidManifest(_))
    ));
    assert!(cache.is_empty(), "invalid JSON must not be cached");
}

struct StubManifestFetcher {
    manifest_result: Mutex<Option<UpdaterResult<HttpDownloadResponse>>>,
    fallback_hits: Arc<AtomicUsize>,
}

impl ArtifactFetcher for StubManifestFetcher {
    fn fetch_bytes(
        &self,
        url: &str,
        _cancel_flag: Option<Arc<AtomicBool>>,
        _on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        if url.contains("full-package.tar.gz") {
            self.fallback_hits.fetch_add(1, Ordering::SeqCst);
            return Ok(HttpDownloadResponse {
                bytes: Vec::new(),
                status_code: 200,
                final_url: url.to_string(),
                active_mirror_name: None,
                etag: None,
            });
        }
        let mut guard = self
            .manifest_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .take()
            .unwrap_or_else(|| Err(UpdaterError::http_status("missing stub response", 404)))
    }
}

#[test]
fn security_and_integrity_errors_never_fall_back_to_unsigned_full_package() {
    let root = unique_temp_dir("fail-closed-fallback");
    let app_dir = root.join("app");
    let updates_dir = root.join("updates");
    fs::create_dir_all(&app_dir).expect("create app dir");
    fs::create_dir_all(&updates_dir).expect("create updates dir");

    let signing_key = SigningKey::from_bytes(&[0x88u8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    let make_req = || IncrementalUpdateRequest {
        target_platform: String::from("linux-x64"),
        asset_base_url: String::from("http://127.0.0.1/v2.0.0"),
        manifest_url_override: Some(String::from("http://127.0.0.1/v2.0.0/manifest.json")),
        current_version: String::from("2.0.0"),
        app_dir: app_dir.clone(),
        updates_dir: updates_dir.clone(),
        updater_binary: app_dir.join("updater"),
        relaunch_exe: app_dir.join("app.bin"),
        signature_verifier: Some(Arc::clone(&verifier) as _),
        full_package_fallback: Some(FullPackageFallback {
            target_version: String::from("2.1.0"),
            url: String::from("http://127.0.0.1/v2.1.0/full-package.tar.gz"),
            expected_sha256: "c".repeat(64),
            size: 1024,
        }),
        max_concurrent_downloads: 1,
        max_connections_per_file: 1,
        concurrency: None,
        github_repo: None,
        channel: ReleaseChannel::Stable,
        channel_index_urls: Vec::new(),
        discovery_high_water_path: None,
    };

    // 1. 验签失败 -> 严禁回退整包
    let bad_sig_hits = Arc::new(AtomicUsize::new(0));
    let other_key = SigningKey::from_bytes(&[0x99u8; 32]);
    let bad_sig_manifest = make_signed_manifest_json(&other_key, "2.1.0", "stable", "linux-x64");
    let fetcher = StubManifestFetcher {
        manifest_result: Mutex::new(Some(Ok(HttpDownloadResponse {
            bytes: bad_sig_manifest.into_bytes(),
            status_code: 200,
            final_url: String::from("http://127.0.0.1/v2.0.0/manifest.json"),
            active_mirror_name: None,
            etag: None,
        }))),
        fallback_hits: Arc::clone(&bad_sig_hits),
    };
    let err = UpdateCoordinator::default()
        .stage_incremental_update(&fetcher, &make_req(), None)
        .expect_err("bad signature must fail closed");
    assert!(matches!(
        err,
        UpdaterError::CoreUpdate(UpdateError::Signature(_))
    ));
    assert_eq!(bad_sig_hits.load(Ordering::SeqCst), 0);

    // 2. 版本降级 -> 严禁回退整包
    let downgrade_hits = Arc::new(AtomicUsize::new(0));
    let downgrade_manifest =
        make_signed_manifest_json(&signing_key, "1.9.0", "stable", "linux-x64");
    let fetcher = StubManifestFetcher {
        manifest_result: Mutex::new(Some(Ok(HttpDownloadResponse {
            bytes: downgrade_manifest.into_bytes(),
            status_code: 200,
            final_url: String::from("http://127.0.0.1/v2.0.0/manifest.json"),
            active_mirror_name: None,
            etag: None,
        }))),
        fallback_hits: Arc::clone(&downgrade_hits),
    };
    let err = UpdateCoordinator::default()
        .stage_incremental_update(&fetcher, &make_req(), None)
        .expect_err("downgrade must fail closed");
    assert!(matches!(
        err,
        UpdaterError::CoreUpdate(UpdateError::InvalidVersion(_))
    ));
    assert_eq!(downgrade_hits.load(Ordering::SeqCst), 0);

    // 3. 疑似劫持 -> 严禁回退整包
    let hijack_hits = Arc::new(AtomicUsize::new(0));
    let fetcher = StubManifestFetcher {
        manifest_result: Mutex::new(Some(Err(UpdaterError::suspected_hijack(
            "captive portal HTML",
            Some(200),
            Some(String::from("text/html")),
        )))),
        fallback_hits: Arc::clone(&hijack_hits),
    };
    let err = UpdateCoordinator::default()
        .stage_incremental_update(&fetcher, &make_req(), None)
        .expect_err("hijack must fail closed");
    assert!(err.is_suspected_hijack());
    assert_eq!(hijack_hits.load(Ordering::SeqCst), 0);

    // 4. 发布公钥在 release 模式下缺钥 Fail-Closed
    assert!(matches!(
        resolve_configured_release_key(None, true),
        Err(UpdateError::Signature(_))
    ));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fast_channel_index_returns_within_aggregation_window_without_waiting_for_slow_source() {
    let signing_key = SigningKey::from_bytes(&[0x44u8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    let fast_body = make_signed_channel_index(
        &signing_key,
        "unbound-ui/demo-app",
        10,
        "2.1.0",
        Some((
            "linux-x64",
            "http://127.0.0.1/v2.1.0/update-manifest-linux-x64.json",
        )),
    );
    let slow_body = make_signed_channel_index(
        &signing_key,
        "unbound-ui/demo-app",
        99,
        "9.9.9",
        Some((
            "linux-x64",
            "http://127.0.0.1/v9.9.9/update-manifest-linux-x64.json",
        )),
    );

    let fast_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        fast_body,
        Duration::ZERO,
        None,
    );
    let slow_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        slow_body,
        Duration::from_millis(2500),
        None,
    );

    let client = MirrorHttpClient::new(SharedNetworkProfile::default(), "unbound-updater-test")
        .expect("build client");
    let cache = ReleaseDiscoveryCache::new();
    let mut options = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    options.channel_index_urls = vec![fast_url];
    options.default_channel_index_url_override = Some(slow_url);
    options.signature_verifier = Some(Arc::clone(&verifier) as _);
    options.aggregation_window = Duration::from_millis(120);

    let started = Instant::now();
    let discovered = discover_release_multi_source_with_cache(&client, &options, &cache)
        .expect("discovery should succeed")
        .expect("fast source release should be selected");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(1000),
        "concurrent discovery must not block on slow source (elapsed={elapsed:?})"
    );
    assert_eq!(discovered.source, DiscoverySource::ChannelIndex);
    assert_eq!(discovered.index_sequence, Some(10));
    assert_eq!(discovered.tag, "v2.1.0");
}

struct StubDiscoveryAndManifestFetcher {
    discovered: Mutex<Option<DiscoveredRelease>>,
    manifest_bytes: Vec<u8>,
    fallback_hits: Arc<AtomicUsize>,
}

impl ArtifactFetcher for StubDiscoveryAndManifestFetcher {
    fn fetch_bytes(
        &self,
        url: &str,
        _cancel_flag: Option<Arc<AtomicBool>>,
        _on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        if url.contains("full-package.tar.gz") {
            self.fallback_hits.fetch_add(1, Ordering::SeqCst);
        }
        Ok(HttpDownloadResponse {
            bytes: self.manifest_bytes.clone(),
            status_code: 200,
            final_url: url.to_string(),
            active_mirror_name: None,
            etag: None,
        })
    }

    fn discover_release_multi_source(
        &self,
        _options: &MultiSourceDiscoveryOptions,
    ) -> UpdaterResult<Option<DiscoveredRelease>> {
        let mut guard = self
            .discovered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.take())
    }
}

#[test]
fn manifest_sha256_mismatch_fails_closed_without_full_package_fallback() {
    let root = unique_temp_dir("manifest-sha256-mismatch");
    let app_dir = root.join("app");
    let updates_dir = root.join("updates");
    fs::create_dir_all(&app_dir).expect("create app dir");
    fs::create_dir_all(&updates_dir).expect("create updates dir");

    let signing_key = SigningKey::from_bytes(&[0xaau8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    let manifest_json = make_signed_manifest_json(&signing_key, "2.1.0", "stable", "linux-x64");
    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let fetcher = StubDiscoveryAndManifestFetcher {
        discovered: Mutex::new(Some(DiscoveredRelease {
            tag: String::from("v2.1.0"),
            version: SemVer::parse("2.1.0").expect("valid semver"),
            prerelease: false,
            asset_base_url: String::from("http://127.0.0.1/v2.1.0"),
            release_url: String::from("https://github.com/unbound-ui/demo-app/releases/tag/v2.1.0"),
            manifest_asset_name: String::from("update-manifest-linux-x64.json"),
            manifest_url: String::from("http://127.0.0.1/v2.1.0/update-manifest-linux-x64.json"),
            from_etag_cache: false,
            source: DiscoverySource::ChannelIndex,
            index_sequence: Some(42),
            manifest_sha256: Some("d".repeat(64)),
            release_notes: None,
        })),
        manifest_bytes: manifest_json.into_bytes(),
        fallback_hits: Arc::clone(&fallback_hits),
    };

    let req = IncrementalUpdateRequest {
        target_platform: String::from("linux-x64"),
        asset_base_url: String::from("http://127.0.0.1/v2.0.0"),
        manifest_url_override: None,
        current_version: String::from("2.0.0"),
        app_dir: app_dir.clone(),
        updates_dir,
        updater_binary: app_dir.join("updater"),
        relaunch_exe: app_dir.join("app.bin"),
        signature_verifier: Some(Arc::clone(&verifier) as _),
        full_package_fallback: Some(FullPackageFallback {
            target_version: String::from("2.1.0"),
            url: String::from("http://127.0.0.1/v2.1.0/full-package.tar.gz"),
            expected_sha256: "c".repeat(64),
            size: 1024,
        }),
        max_concurrent_downloads: 1,
        max_connections_per_file: 1,
        concurrency: None,
        github_repo: Some(String::from("unbound-ui/demo-app")),
        channel: ReleaseChannel::Stable,
        channel_index_urls: Vec::new(),
        discovery_high_water_path: None,
    };

    let err = UpdateCoordinator::default()
        .stage_incremental_update(&fetcher, &req, None)
        .expect_err("manifest sha256 mismatch must fail closed");
    assert!(matches!(
        err,
        UpdaterError::CoreUpdate(UpdateError::ChecksumMismatch { .. })
    ));
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn github_api_discovery_uses_mirror_when_origin_fails_and_respects_direct_only() {
    let releases_json = r#"[{
        "tag_name": "v2.5.0",
        "draft": false,
        "prerelease": false,
        "html_url": "https://github.com/unbound-ui/demo-app/releases/tag/v2.5.0",
        "assets": [{
            "name": "update-manifest-linux-x64.json",
            "browser_download_url": "https://github.com/unbound-ui/demo-app/releases/download/v2.5.0/update-manifest-linux-x64.json"
        }]
    }]"#;
    let mirror_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        String::from(releases_json),
        Duration::ZERO,
        None,
    );
    let mirror_origin = mirror_url
        .rsplit_once('/')
        .map(|(prefix, _)| prefix.to_string())
        .unwrap();

    // 模拟不可达 origin（立即返回 503），启用镜像时应通过镜像成功发现新版本
    let origin_503 = spawn_single_response_server(
        "503 Service Unavailable",
        "text/plain",
        String::from("down"),
        Duration::ZERO,
        None,
    );

    let mut profile = SharedNetworkProfile::default();
    profile.proxy.mode = unbound_updater::ProxyMode::Direct;
    profile.mirror_rules = vec![unbound_updater::UrlMirrorRule {
        id: String::from("test-api-mirror"),
        name: String::from("Test API Mirror"),
        enabled: true,
        mode: unbound_updater::MirrorRuleMode::HostReplace,
        match_patterns: vec![String::from("127.0.0.1")],
        target: mirror_origin.clone(),
        priority: 10,
        bypass_proxy: true,
        fallback_to_origin: true,
        last_latency_ms: None,
        builtin: false,
    }];
    let client = MirrorHttpClient::new(profile.clone(), "unbound-test/1.0").expect("client");
    let cache = ReleaseDiscoveryCache::new();

    let discovered = discover_github_release_from_api_url(
        &client,
        &origin_503,
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some("2.0.0"),
        &cache,
        None,
    )
    .expect("mirror fallback for GitHub API must succeed")
    .expect("v2.5.0 should be discovered");
    assert_eq!(discovered.tag, "v2.5.0");
    assert_eq!(discovered.source, DiscoverySource::GitHubApi);

    // DirectOnly 模式下不得走镜像，必须直连并暴露 origin 503 错误
    let origin_503_direct = spawn_single_response_server(
        "503 Service Unavailable",
        "text/plain",
        String::from("down"),
        Duration::ZERO,
        None,
    );
    profile.mirror_routing_mode = unbound_updater::MirrorRoutingMode::DirectOnly;
    let direct_client = MirrorHttpClient::new(profile, "unbound-test/1.0").expect("direct client");
    let direct_cache = ReleaseDiscoveryCache::new();
    let err = discover_github_release_from_api_url(
        &direct_client,
        &origin_503_direct,
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some("2.0.0"),
        &direct_cache,
        None,
    )
    .expect_err("DirectOnly must bypass mirrors and return origin failure");
    assert!(err.is_network_related());
}

#[test]
fn unsigned_stable_discovery_succeeds_via_latest_manifest_when_api_fails() {
    let manifest = UpdateManifest {
        schema_version: 1,
        version: String::from("2.6.0"),
        channel: String::from("stable"),
        platform: String::from("linux-x64"),
        published_at: String::from("2026-12-23T00:00:00Z"),
        full_package: None,
        components: Vec::new(),
        files: vec![ManifestFile {
            path: String::from("app.bin"),
            sha256: "a".repeat(64),
            size: 1024,
            executable: true,
            component: String::from("app"),
            archive_url: String::from("http://127.0.0.1/app.pjlz"),
            archive_sha256: "b".repeat(64),
            archive_size: 512,
            compression: String::from("lz"),
        }],
        deltas: Vec::new(),
        removed_files: Vec::new(),
        min_launcher_version: None,
        release_notes: None,
        signature_ed25519_hex: None,
    };
    let latest_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        manifest.to_json_pretty(),
        Duration::ZERO,
        None,
    );
    let api_503 = spawn_single_response_server(
        "503 Service Unavailable",
        "text/plain",
        String::from("api unavailable"),
        Duration::ZERO,
        None,
    );

    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();
    let mut opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    opts.latest_manifest_url_override = Some(latest_url.clone());
    opts.api_url_override = Some(api_503);
    opts.signature_verifier = None;

    let discovered = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect("unsigned stable discovery must succeed via latest manifest when API fails")
        .expect("v2.6.0 should be discovered");
    assert_eq!(discovered.source, DiscoverySource::LatestPlatformManifest);
    assert_eq!(discovered.tag, "v2.6.0");
    assert_eq!(discovered.manifest_url, latest_url);
}

#[test]
fn stable_discovery_races_latest_manifest_and_api_concurrently() {
    let manifest = UpdateManifest {
        schema_version: 1,
        version: String::from("2.7.0"),
        channel: String::from("stable"),
        platform: String::from("linux-x64"),
        published_at: String::from("2026-12-23T00:00:00Z"),
        full_package: None,
        components: Vec::new(),
        files: vec![ManifestFile {
            path: String::from("app.bin"),
            sha256: "a".repeat(64),
            size: 1024,
            executable: true,
            component: String::from("app"),
            archive_url: String::from("http://127.0.0.1/app.pjlz"),
            archive_sha256: "b".repeat(64),
            archive_size: 512,
            compression: String::from("lz"),
        }],
        deltas: Vec::new(),
        removed_files: Vec::new(),
        min_launcher_version: None,
        release_notes: None,
        signature_ed25519_hex: None,
    };

    // 场景 A：API 慢响应 2s，latest manifest 立即返回 -> 竞速应在 <800ms 内由 latest manifest 胜出
    let fast_latest = spawn_single_response_server(
        "200 OK",
        "application/json",
        manifest.to_json_pretty(),
        Duration::ZERO,
        None,
    );
    let slow_api = spawn_single_response_server(
        "200 OK",
        "application/json",
        String::from("[]"),
        Duration::from_secs(2),
        None,
    );
    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();
    let mut opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    opts.latest_manifest_url_override = Some(fast_latest);
    opts.api_url_override = Some(slow_api);
    let started = Instant::now();
    let res = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect("race should succeed via fast latest manifest")
        .expect("update found");
    let elapsed = started.elapsed();
    assert_eq!(res.source, DiscoverySource::LatestPlatformManifest);
    assert_eq!(res.tag, "v2.7.0");
    assert!(
        elapsed < Duration::from_millis(800),
        "latest manifest should win race without waiting for 2s slow API, took {elapsed:?}"
    );

    // 场景 B：latest manifest 慢响应 2s，API 立即返回 -> 竞速应在 <800ms 内由 API 胜出
    let slow_latest = spawn_single_response_server(
        "200 OK",
        "application/json",
        manifest.to_json_pretty(),
        Duration::from_secs(2),
        None,
    );
    let releases_json = r#"[{
        "tag_name": "v2.8.0",
        "draft": false,
        "prerelease": false,
        "html_url": "https://github.com/unbound-ui/demo-app/releases/tag/v2.8.0",
        "assets": [{
            "name": "update-manifest-linux-x64.json",
            "browser_download_url": "https://github.com/unbound-ui/demo-app/releases/download/v2.8.0/update-manifest-linux-x64.json"
        }]
    }]"#;
    let fast_api = spawn_single_response_server(
        "200 OK",
        "application/json",
        String::from(releases_json),
        Duration::ZERO,
        None,
    );
    let mut opts_b = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    opts_b.latest_manifest_url_override = Some(slow_latest);
    opts_b.api_url_override = Some(fast_api);
    let started_b = Instant::now();
    let res_b = discover_release_multi_source_with_cache(&client, &opts_b, &cache)
        .expect("race should succeed via fast API")
        .expect("update found");
    let elapsed_b = started_b.elapsed();
    assert_eq!(res_b.source, DiscoverySource::GitHubApi);
    assert_eq!(res_b.tag, "v2.8.0");
    assert!(
        elapsed_b < Duration::from_millis(800),
        "API should win race without waiting for 2s slow latest manifest, took {elapsed_b:?}"
    );
}

#[test]
fn signed_stable_discovery_rejects_unsigned_latest_manifest_fail_closed() {
    let signing_key = SigningKey::from_bytes(&[0xbbu8; 32]);
    let pub_hex = encode_hex_lower(&signing_key.verifying_key().to_bytes());
    let verifier = Arc::new(
        Ed25519ManifestVerifier::from_public_key_hex(Some(&pub_hex)).expect("valid verifier"),
    );

    let unsigned_manifest = UpdateManifest {
        schema_version: 1,
        version: String::from("3.1.0"),
        channel: String::from("stable"),
        platform: String::from("linux-x64"),
        published_at: String::from("2026-12-23T00:00:00Z"),
        full_package: None,
        components: Vec::new(),
        files: vec![ManifestFile {
            path: String::from("app.bin"),
            sha256: "a".repeat(64),
            size: 1024,
            executable: true,
            component: String::from("app"),
            archive_url: String::from("http://127.0.0.1/app.pjlz"),
            archive_sha256: "b".repeat(64),
            archive_size: 512,
            compression: String::from("lz"),
        }],
        deltas: Vec::new(),
        removed_files: Vec::new(),
        min_launcher_version: None,
        release_notes: None,
        signature_ed25519_hex: None,
    };

    let index_404 = spawn_single_response_server(
        "404 Not Found",
        "text/plain",
        String::from("Not Found"),
        Duration::ZERO,
        None,
    );
    let unsigned_latest_url = spawn_single_response_server(
        "200 OK",
        "application/json",
        unsigned_manifest.to_json_pretty(),
        Duration::ZERO,
        None,
    );
    let api_503 = spawn_single_response_server(
        "503 Service Unavailable",
        "text/plain",
        String::from("down"),
        Duration::ZERO,
        None,
    );

    let client = test_client();
    let cache = ReleaseDiscoveryCache::new();
    let mut opts = MultiSourceDiscoveryOptions::new(
        "unbound-ui/demo-app",
        ReleaseChannel::Stable,
        "linux-x64",
        Some(String::from("2.0.0")),
    );
    opts.default_channel_index_url_override = Some(index_404);
    opts.latest_manifest_url_override = Some(unsigned_latest_url);
    opts.api_url_override = Some(api_503);
    opts.signature_verifier = Some(verifier);

    let err = discover_release_multi_source_with_cache(&client, &opts, &cache)
        .expect_err("signed stable discovery must reject unsigned latest manifest");
    assert!(
        matches!(err, UpdaterError::CoreUpdate(UpdateError::Signature(_)))
            || err.is_network_related(),
        "expected signature or fallback error, got: {err:?}"
    );
}
