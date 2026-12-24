//! 已验签清单内存缓存与恢复下载快速路径集成测试（零外网依赖）。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signer, SigningKey};
use unbound_updater::core::{ManifestFile, SemVer, UpdateManifest, sha256_hex};
use unbound_updater::{
    ArtifactFetcher, CoordinatorPhase, DEFAULT_MANIFEST_CACHE_TTL, DiscoveredRelease,
    DiscoverySource, DownloadChunkCallback, Ed25519ManifestVerifier, FullPackageFallback,
    HttpDownloadResponse, IncrementalUpdateRequest, MultiSourceDiscoveryOptions, ReleaseChannel,
    ThrottledProgressReporter, UpdateCoordinator, UpdateProgressPhase, UpdaterError, UpdaterResult,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "unbound-updater-manifest-cache-{label}-{}-{nanos}",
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

fn build_manifest_json(
    version: &str,
    platform: &str,
    asset_url: &str,
    asset_bytes: &[u8],
    signing_key: Option<&SigningKey>,
) -> String {
    let file_sha = sha256_hex(asset_bytes);
    let mut manifest = UpdateManifest {
        schema_version: 1,
        version: version.to_string(),
        channel: String::from("stable"),
        platform: platform.to_string(),
        published_at: String::from("2026-12-21T00:00:00Z"),
        full_package: None,
        components: Vec::new(),
        files: vec![ManifestFile {
            path: String::from("app.bin"),
            sha256: file_sha.clone(),
            size: asset_bytes.len() as u64,
            executable: true,
            component: String::from("app"),
            archive_url: asset_url.to_string(),
            archive_sha256: file_sha,
            archive_size: asset_bytes.len() as u64,
            compression: String::from("none"),
        }],
        deltas: Vec::new(),
        removed_files: Vec::new(),
        min_launcher_version: None,
        release_notes: None,
        signature_ed25519_hex: None,
    };
    if let Some(key) = signing_key {
        let payload = manifest.canonical_signing_bytes();
        manifest.signature_ed25519_hex = Some(encode_hex_lower(&key.sign(&payload).to_bytes()));
    }
    manifest.to_json_pretty()
}

fn make_request(
    base_dir: &Path,
    repo: &str,
    current_version: &str,
    platform: &str,
    verifier: Option<Arc<dyn unbound_updater::ManifestSignatureVerifier + Send + Sync>>,
    fallback: Option<FullPackageFallback>,
) -> IncrementalUpdateRequest {
    let app_dir = base_dir.join("app");
    let updates_dir = base_dir.join("updates");
    let _ = fs::create_dir_all(&app_dir);
    let _ = fs::create_dir_all(&updates_dir);
    IncrementalUpdateRequest {
        target_platform: platform.to_string(),
        asset_base_url: String::new(),
        manifest_url_override: None,
        current_version: current_version.to_string(),
        app_dir: app_dir.clone(),
        updates_dir,
        updater_binary: app_dir.join("updater"),
        relaunch_exe: app_dir.join("app.bin"),
        signature_verifier: verifier,
        full_package_fallback: fallback,
        max_concurrent_downloads: 1,
        max_connections_per_file: 1,
        concurrency: None,
        github_repo: Some(repo.to_string()),
        channel: ReleaseChannel::Stable,
        channel_index_urls: Vec::new(),
        discovery_high_water_path: None,
    }
}

fn make_recording_coordinator() -> (UpdateCoordinator, Arc<Mutex<Vec<UpdateProgressPhase>>>) {
    let phases = Arc::new(Mutex::new(Vec::new()));
    let phases_clone = Arc::clone(&phases);
    let reporter = ThrottledProgressReporter::new(Arc::new(move |snap| {
        phases_clone
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(snap.phase);
    }));
    (UpdateCoordinator::new(reporter), phases)
}

fn drain_phases(phases: &Arc<Mutex<Vec<UpdateProgressPhase>>>) -> Vec<UpdateProgressPhase> {
    std::mem::take(
        &mut *phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

#[derive(Clone)]
struct StubResponse {
    status_code: u16,
    body: Vec<u8>,
}

struct StubFetcher {
    discovery_calls: AtomicUsize,
    manifest_calls: AtomicUsize,
    asset_calls: AtomicUsize,
    discovery_results: Mutex<Vec<UpdaterResult<Option<DiscoveredRelease>>>>,
    default_discovery: Mutex<Option<DiscoveredRelease>>,
    responses: Mutex<BTreeMap<String, Vec<StubResponse>>>,
    default_responses: Mutex<BTreeMap<String, StubResponse>>,
    pause_on_asset: Option<Arc<UpdateCoordinator>>,
}

impl StubFetcher {
    fn new(discovered: Option<DiscoveredRelease>) -> Self {
        Self {
            discovery_calls: AtomicUsize::new(0),
            manifest_calls: AtomicUsize::new(0),
            asset_calls: AtomicUsize::new(0),
            discovery_results: Mutex::new(Vec::new()),
            default_discovery: Mutex::new(discovered),
            responses: Mutex::new(BTreeMap::new()),
            default_responses: Mutex::new(BTreeMap::new()),
            pause_on_asset: None,
        }
    }

    fn set_default_response(&self, url: impl Into<String>, status_code: u16, body: Vec<u8>) {
        self.default_responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(url.into(), StubResponse { status_code, body });
    }

    fn push_response(&self, url: impl Into<String>, status_code: u16, body: Vec<u8>) {
        self.responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(url.into())
            .or_default()
            .push(StubResponse { status_code, body });
    }

    fn push_discovery_result(&self, res: UpdaterResult<Option<DiscoveredRelease>>) {
        self.discovery_results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(res);
    }

    fn set_default_discovery(&self, discovered: Option<DiscoveredRelease>) {
        *self
            .default_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = discovered;
    }

    fn set_pause_on_asset(&mut self, coord: Arc<UpdateCoordinator>) {
        self.pause_on_asset = Some(coord);
    }
}

impl ArtifactFetcher for StubFetcher {
    fn fetch_bytes(
        &self,
        url: &str,
        _cancel_flag: Option<Arc<AtomicBool>>,
        _on_chunk: Option<DownloadChunkCallback<'_>>,
    ) -> UpdaterResult<HttpDownloadResponse> {
        if url.contains("update-manifest-") {
            self.manifest_calls.fetch_add(1, Ordering::SeqCst);
        } else {
            self.asset_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(ref coord) = self.pause_on_asset {
                let _ = coord.pause_active();
            }
        }

        let queued = {
            let mut map = self
                .responses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.get_mut(url).and_then(|q| {
                if q.is_empty() {
                    None
                } else {
                    Some(q.remove(0))
                }
            })
        };
        let resp = match queued {
            Some(r) => r,
            None => self
                .default_responses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(url)
                .cloned()
                .ok_or_else(|| {
                    UpdaterError::http_status(format!("missing stub url: {url}"), 404)
                })?,
        };

        if resp.status_code >= 400 {
            return Err(UpdaterError::http_status(
                format!("stub HTTP {} for {url}", resp.status_code),
                resp.status_code,
            ));
        }

        Ok(HttpDownloadResponse {
            bytes: resp.body,
            status_code: resp.status_code,
            final_url: url.to_string(),
            active_mirror_name: None,
            etag: None,
        })
    }

    fn discover_release_multi_source(
        &self,
        _options: &MultiSourceDiscoveryOptions,
    ) -> UpdaterResult<Option<DiscoveredRelease>> {
        self.discovery_calls.fetch_add(1, Ordering::SeqCst);
        let queued = {
            let mut q = self
                .discovery_results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0))
            }
        };
        match queued {
            Some(res) => res,
            None => Ok(self
                .default_discovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()),
        }
    }
}

fn discovered_release(version: &str, base_url: &str, manifest_url: &str) -> DiscoveredRelease {
    DiscoveredRelease {
        tag: format!("v{version}"),
        version: SemVer::parse(version).expect("valid semver"),
        prerelease: false,
        asset_base_url: base_url.to_string(),
        release_url: format!("https://example.invalid/releases/tag/v{version}"),
        manifest_asset_name: String::from("update-manifest-linux-x64.json"),
        manifest_url: manifest_url.to_string(),
        from_etag_cache: false,
        source: DiscoverySource::GitHubApi,
        index_sequence: None,
        manifest_sha256: None,
        release_notes: None,
    }
}

#[test]
fn default_manifest_cache_ttl_is_fifteen_minutes() {
    assert_eq!(DEFAULT_MANIFEST_CACHE_TTL, Duration::from_secs(15 * 60));
}

#[test]
fn check_then_stage_hits_cache_and_skips_discovery_and_checking() {
    let dir = unique_temp_dir("check-then-stage");
    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"binary-v2.0.0".to_vec();
    let manifest_json = build_manifest_json("2.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let (coord, phases) = make_recording_coordinator();
    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    let summary = coord
        .check_incremental_update(&fetcher, &req, None)
        .expect("check succeeds");
    assert!(summary.update_available);
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 1);
    let check_phases = drain_phases(&phases);
    assert!(check_phases.contains(&UpdateProgressPhase::Checking));

    let report = coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect("stage hits cache");
    assert_eq!(report.target_version, "2.0.0");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.asset_calls.load(Ordering::SeqCst), 1);
    let stage_phases = drain_phases(&phases);
    assert!(
        !stage_phases.contains(&UpdateProgressPhase::Checking),
        "cache hit must skip Checking phase, got: {stage_phases:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pause_then_resume_hits_cache_and_skips_discovery_and_checking() {
    let dir = unique_temp_dir("pause-resume");
    let manifest_url = "https://example.invalid/v2.1.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.1.0/app.bin";
    let asset_bytes = b"binary-v2.1.0".to_vec();
    let manifest_json = build_manifest_json("2.1.0", "linux-x64", asset_url, &asset_bytes, None);

    let (coord, phases) = make_recording_coordinator();
    let coord_arc = Arc::new(coord);
    let mut fetcher = StubFetcher::new(Some(discovered_release(
        "2.1.0",
        "https://example.invalid/v2.1.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);
    fetcher.set_pause_on_asset(Arc::clone(&coord_arc));

    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    // 首次下载走完整发现并写入缓存，随后在资产下载时触发暂停
    let first = coord_arc.stage_incremental_update(&fetcher, &req, None);
    assert!(matches!(first, Err(UpdaterError::Paused)));
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 1);
    assert!(matches!(coord_arc.phase(), CoordinatorPhase::Paused { .. }));
    drain_phases(&phases);

    // 恢复下载不再触发暂停，应直接命中缓存并跳过发现与 Checking
    fetcher.pause_on_asset = None;
    let report = coord_arc
        .stage_incremental_update(&fetcher, &req, None)
        .expect("resume hits cache and succeeds");
    assert_eq!(report.target_version, "2.1.0");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 1);
    let resume_phases = drain_phases(&phases);
    assert!(
        !resume_phases.contains(&UpdateProgressPhase::Checking),
        "resume cache hit must skip Checking phase, got: {resume_phases:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fixed_ttl_expires_without_sliding_on_hit() {
    let dir = unique_temp_dir("fixed-ttl");
    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"binary-v2.0.0".to_vec();
    let manifest_json = build_manifest_json("2.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let (coord, phases) = make_recording_coordinator();
    let coord = coord.with_manifest_cache_ttl(Duration::from_millis(80));
    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    coord
        .check_incremental_update(&fetcher, &req, None)
        .expect("initial check");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);

    // 45ms 时命中缓存，不应延长固定 TTL
    thread::sleep(Duration::from_millis(45));
    drain_phases(&phases);
    coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect("stage before ttl expiry hits cache");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    assert!(!drain_phases(&phases).contains(&UpdateProgressPhase::Checking));

    // 再过 55ms（总计 ~100ms > 80ms），即便中间命中过也必须过期
    thread::sleep(Duration::from_millis(55));
    drain_phases(&phases);
    coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect("stage after fixed ttl expiry rediscovers");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 2);
    assert!(drain_phases(&phases).contains(&UpdateProgressPhase::Checking));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn zero_ttl_disables_manifest_cache() {
    let dir = unique_temp_dir("zero-ttl");
    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"binary-v2.0.0".to_vec();
    let manifest_json = build_manifest_json("2.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let (coord, phases) = make_recording_coordinator();
    let coord = coord.with_manifest_cache_ttl(Duration::ZERO);
    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    coord
        .check_incremental_update(&fetcher, &req, None)
        .expect("check");
    drain_phases(&phases);
    coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect("stage without cache");

    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 2);
    assert!(drain_phases(&phases).contains(&UpdateProgressPhase::Checking));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn capacity_limit_evicts_oldest_entry() {
    let dir = unique_temp_dir("capacity-evict");
    let manifest_url = "https://example.invalid/v9.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v9.0.0/app.bin";
    let asset_bytes = b"binary-v9.0.0".to_vec();
    let manifest_json = build_manifest_json("9.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "9.0.0",
        "https://example.invalid/v9.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let (coord, _) = make_recording_coordinator();

    // 插入 9 条不同仓库上下文，第 0 条应按 verified_at 最旧被淘汰
    let reqs: Vec<IncrementalUpdateRequest> = (0..9)
        .map(|i| {
            make_request(
                &dir,
                &format!("org/repo-{i}"),
                "1.0.0",
                "linux-x64",
                None,
                None,
            )
        })
        .collect();

    for req in &reqs {
        coord
            .check_incremental_update(&fetcher, req, None)
            .expect("check populates cache");
    }
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 9);

    // 第 8 条仍在缓存中 -> 命中，发现计数不变
    coord
        .stage_incremental_update(&fetcher, &reqs[8], None)
        .expect("newest entry hits cache");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 9);

    // 第 0 条已被淘汰 -> 未命中，触发重新发现
    coord
        .stage_incremental_update(&fetcher, &reqs[0], None)
        .expect("oldest entry evicted and rediscovers");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 10);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verifier_identity_switch_invalidates_cache_hit() {
    let dir = unique_temp_dir("verifier-ptr-eq");
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let pub_key_bytes = signing_key.verifying_key().to_bytes();
    let v1: Arc<dyn unbound_updater::ManifestSignatureVerifier + Send + Sync> = Arc::new(
        Ed25519ManifestVerifier::from_public_key_bytes(pub_key_bytes).expect("valid public key"),
    );
    let v2: Arc<dyn unbound_updater::ManifestSignatureVerifier + Send + Sync> = Arc::new(
        Ed25519ManifestVerifier::from_public_key_bytes(pub_key_bytes).expect("valid public key"),
    );

    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"signed-binary-v2.0.0".to_vec();
    let manifest_json = build_manifest_json(
        "2.0.0",
        "linux-x64",
        asset_url,
        &asset_bytes,
        Some(&signing_key),
    );

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let (coord, _) = make_recording_coordinator();
    let req_v1 = make_request(&dir, "org/repo", "1.0.0", "linux-x64", Some(v1), None);
    let req_v2 = make_request(&dir, "org/repo", "1.0.0", "linux-x64", Some(v2), None);

    coord
        .check_incremental_update(&fetcher, &req_v1, None)
        .expect("check with v1");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);

    // 即使公钥字节相同，不同 Arc 实例必须 miss（Arc::ptr_eq）
    coord
        .stage_incremental_update(&fetcher, &req_v2, None)
        .expect("stage with distinct verifier arc");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn explicit_invalidate_manifest_cache_clears_entries() {
    let dir = unique_temp_dir("explicit-invalidate");
    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"binary-v2.0.0".to_vec();
    let manifest_json = build_manifest_json("2.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let (coord, phases) = make_recording_coordinator();
    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    coord
        .check_incremental_update(&fetcher, &req, None)
        .expect("check");
    coord.invalidate_manifest_cache();
    drain_phases(&phases);

    coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect("stage after invalidate");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 2);
    assert!(drain_phases(&phases).contains(&UpdateProgressPhase::Checking));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cache_hit_asset_404_falls_back_once_to_full_discovery() {
    let dir = unique_temp_dir("cache-404-fallback");
    let old_manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let old_asset_url = "https://example.invalid/v2.0.0/app.bin";
    let new_manifest_url = "https://example.invalid/v2.1.0/update-manifest-linux-x64.json";
    let new_asset_url = "https://example.invalid/v2.1.0/app.bin";
    let old_bytes = b"binary-v2.0.0".to_vec();
    let new_bytes = b"binary-v2.1.0".to_vec();

    let old_manifest = build_manifest_json("2.0.0", "linux-x64", old_asset_url, &old_bytes, None);
    let new_manifest = build_manifest_json("2.1.0", "linux-x64", new_asset_url, &new_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        old_manifest_url,
    )));
    fetcher.set_default_response(old_manifest_url, 200, old_manifest.into_bytes());
    fetcher.set_default_response(old_asset_url, 404, Vec::new());
    fetcher.set_default_response(new_manifest_url, 200, new_manifest.into_bytes());
    fetcher.set_default_response(new_asset_url, 200, new_bytes);

    let (coord, phases) = make_recording_coordinator();
    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    coord
        .check_incremental_update(&fetcher, &req, None)
        .expect("check caches v2.0.0");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    drain_phases(&phases);

    // 远端版本升级到 v2.1.0 且旧资产已 404：命中缓存 -> 资产 404 -> 失效并切回 Checking -> 单次回退成功
    fetcher.set_default_discovery(Some(discovered_release(
        "2.1.0",
        "https://example.invalid/v2.1.0",
        new_manifest_url,
    )));

    let report = coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect("single fallback recovers to v2.1.0");
    assert_eq!(report.target_version, "2.1.0");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 2);
    assert!(drain_phases(&phases).contains(&UpdateProgressPhase::Checking));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn non_cache_path_asset_404_does_not_rediscover() {
    let dir = unique_temp_dir("non-cache-404");
    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"binary-v2.0.0".to_vec();
    let manifest_json = build_manifest_json("2.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.set_default_response(manifest_url, 200, manifest_json.into_bytes());
    fetcher.set_default_response(asset_url, 404, Vec::new());

    let (coord, _) = make_recording_coordinator();
    let req = make_request(&dir, "org/repo", "1.0.0", "linux-x64", None, None);

    let err = coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect_err("non-cache asset 404 must fail directly");
    assert!(err.is_not_found());
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.manifest_calls.load(Ordering::SeqCst), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn security_error_is_fail_closed_and_invalidates_cache() {
    let dir = unique_temp_dir("security-fail-closed");
    let signing_key = SigningKey::from_bytes(&[9u8; 32]);
    let verifier: Arc<dyn unbound_updater::ManifestSignatureVerifier + Send + Sync> = Arc::new(
        Ed25519ManifestVerifier::from_public_key_bytes(signing_key.verifying_key().to_bytes())
            .expect("valid public key"),
    );

    let manifest_url = "https://example.invalid/v2.0.0/update-manifest-linux-x64.json";
    let asset_url = "https://example.invalid/v2.0.0/app.bin";
    let asset_bytes = b"signed-binary-v2.0.0".to_vec();
    let valid_manifest = build_manifest_json(
        "2.0.0",
        "linux-x64",
        asset_url,
        &asset_bytes,
        Some(&signing_key),
    );
    // 构造未签名的伪造清单触发验签失败
    let tampered_manifest =
        build_manifest_json("2.0.0", "linux-x64", asset_url, &asset_bytes, None);

    let fetcher = StubFetcher::new(Some(discovered_release(
        "2.0.0",
        "https://example.invalid/v2.0.0",
        manifest_url,
    )));
    fetcher.push_response(manifest_url, 200, valid_manifest.into_bytes());
    fetcher.push_response(manifest_url, 200, tampered_manifest.into_bytes());
    fetcher.set_default_response(asset_url, 200, asset_bytes);

    let fallback = FullPackageFallback {
        target_version: String::from("2.0.0"),
        url: String::from("https://example.invalid/v2.0.0/full.tar.gz"),
        expected_sha256: "0".repeat(64),
        size: 128,
    };

    let (coord, _) = make_recording_coordinator();
    let req = make_request(
        &dir,
        "org/repo",
        "1.0.0",
        "linux-x64",
        Some(verifier),
        Some(fallback),
    );

    // 首次检查写入合法缓存
    coord
        .check_incremental_update(&fetcher, &req, None)
        .expect("initial valid check");
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 1);

    // 第二次检查遭遇验签失败：必须 Fail-Closed 且失效同键缓存
    let err = coord
        .check_incremental_update(&fetcher, &req, None)
        .expect_err("tampered manifest must fail closed");
    assert!(err.is_security_or_integrity_error());
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 2);

    // 随后发起暂存：缓存已失效，必须重新发现并拉取清单，绝不能命中旧缓存或回退整包
    fetcher.push_discovery_result(Err(UpdaterError::http_status("forbidden", 403)));
    let stage_err = coord
        .stage_incremental_update(&fetcher, &req, None)
        .expect_err("cache must have been invalidated by security error");
    assert!(!stage_err.is_not_found());
    assert_eq!(fetcher.discovery_calls.load(Ordering::SeqCst), 3);
    let _ = fs::remove_dir_all(&dir);
}
