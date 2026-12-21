//! 100% 离线确定性集成测试套件。
//!
//! 严格围绕公开 API 契约验证：版本比较与通道过滤、SHA-256 正确与篡改拒绝、
//! `SHA256SUMS.txt` 边界解析、路径穿越拦截、四种 `InstallLayout` 原子替换、
//! 替换中途失败自动回滚以及历史 `.old` 备份文件清理。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use unbound_updater_core::{
    CHANNEL_INDEX_FILENAME, CHANNEL_INDEX_SCHEMA_VERSION, CHECKSUM_MANIFEST_NAME, ChannelEntry,
    ChannelIndex, ChannelPlatformAsset, ChecksumVerifier, ExternalUpdaterSpec, InstallLayout,
    ManifestSignatureVerifier, MemoryArchiveExtractor, MemoryReleaseSource, PlatformTarget,
    ReleaseAsset, ReleaseChannel, ReleaseMetadata, SemVer, UpdateConfig, UpdateError,
    UpdateResult, UpdaterEngine, VersionPolicy, cleanup_old_backups,
    extract_tag_from_redirect_url, is_safe_relative_path, normalize_tag,
    parse_and_verify_channel_index, parse_github_releases_json, parse_sha256sums, sha256_hex,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 零第三方依赖的 RAII 临时测试目录。
struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(label: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pengj-updater-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn semver_parsing_ordering_and_channel_policy() {
    let v020_alpha = SemVer::parse("v0.2.0-alpha.2").expect("parse alpha.2");
    let v020_alpha10 = SemVer::parse("0.2.0-alpha.10").expect("parse alpha.10");
    let v020_rc1 = SemVer::parse("v0.2.0-rc.1+build.42").expect("parse rc with build metadata");
    let v020 = SemVer::parse("0.2.0").expect("parse stable");
    let v030 = SemVer::parse("v0.3.0").expect("parse next minor");

    // 预发布数字标识按数值比较：alpha.2 < alpha.10 < rc.1 < 正式版 < 下一版本
    assert!(v020_alpha < v020_alpha10);
    assert!(v020_alpha10 < v020_rc1);
    assert!(v020_rc1 < v020);
    assert!(v020 < v030);
    assert!(v020_rc1.is_prerelease());
    assert!(!v020.is_prerelease());
    assert_eq!(v020_rc1.to_tag(), "v0.2.0-rc.1");

    // 非法版本号必须报错
    assert!(matches!(
        SemVer::parse("not-a-version"),
        Err(UpdateError::InvalidVersion(_))
    ));
    assert!(matches!(
        SemVer::parse("1.2"),
        Err(UpdateError::InvalidVersion(_))
    ));
    assert!(matches!(
        SemVer::parse("1.2.3-"),
        Err(UpdateError::InvalidVersion(_))
    ));

    let (tag, parsed) = normalize_tag("0.4.5").expect("normalize tag");
    assert_eq!(tag, "v0.4.5");
    assert_eq!(parsed.to_version_string(), "0.4.5");

    assert_eq!(
        extract_tag_from_redirect_url(
            "https://github.com/pengjiaxusz/pengj-env/releases/tag/v0.5.0/"
        ),
        Some(String::from("v0.5.0"))
    );
    assert_eq!(
        extract_tag_from_redirect_url("https://github.com/pengjiaxusz/pengj-env/releases"),
        None
    );

    // 通道过滤测试：Stable 过滤预发布，Prerelease 允许选中更高预发布
    let releases = vec![
        ReleaseMetadata::github("pengjiaxusz/demo", "v0.2.0", false).expect("0.2.0"),
        ReleaseMetadata::github("pengjiaxusz/demo", "v0.3.0-rc.1", true).expect("0.3.0-rc.1"),
        ReleaseMetadata::github("pengjiaxusz/demo", "v0.1.9", false).expect("0.1.9"),
    ];

    let stable = VersionPolicy::stable();
    assert_eq!(stable.channel, ReleaseChannel::Stable);
    assert_eq!(
        stable.select_latest(&releases).map(|r| r.tag.as_str()),
        Some("v0.2.0")
    );
    assert!(!stable.should_update(&v020, &v020));
    assert!(!stable.should_update(&v030, &v020));
    assert!(
        stable
            .with_allow_reinstall(true)
            .should_update(&v020, &v020)
    );
    assert!(
        stable
            .with_allow_downgrade(true)
            .should_update(&v030, &v020)
    );

    let pre = VersionPolicy::prerelease();
    assert_eq!(
        pre.select_latest(&releases).map(|r| r.tag.as_str()),
        Some("v0.3.0-rc.1")
    );
}

#[test]
fn sha256_nist_vectors_and_manifest_parsing_edges() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    let abc_hash = ChecksumVerifier::compute_hex(b"abc");
    let manifest = format!(
        "\
# checksum manifest comment
{upper}  app-linux-x86_64.tar.gz
{abc_hash} *app-windows-x86_64.zip
{abc_hash}  ./app-macos-arm64.tar.gz
short_hash  invalid.tar.gz
not_hex_0000000000000000000000000000000000000000000000000000000g  bad.tar.gz
",
        upper = abc_hash.to_ascii_uppercase()
    );

    let parsed = parse_sha256sums(&manifest);
    assert_eq!(parsed.len(), 3);
    assert_eq!(
        parsed.get("app-linux-x86_64.tar.gz").map(String::as_str),
        Some(abc_hash.as_str())
    );
    assert_eq!(
        parsed.get("app-windows-x86_64.zip").map(String::as_str),
        Some(abc_hash.as_str())
    );
    assert_eq!(
        parsed.get("app-macos-arm64.tar.gz").map(String::as_str),
        Some(abc_hash.as_str())
    );

    assert!(
        ChecksumVerifier::verify_against_manifest("app-linux-x86_64.tar.gz", b"abc", &manifest)
            .is_ok()
    );
    assert!(matches!(
        ChecksumVerifier::verify_against_manifest(
            "app-linux-x86_64.tar.gz",
            b"tampered",
            &manifest
        ),
        Err(UpdateError::ChecksumMismatch { .. })
    ));
    assert!(matches!(
        ChecksumVerifier::verify_against_manifest("missing.tar.gz", b"abc", &manifest),
        Err(UpdateError::MissingChecksum(_))
    ));
}

#[test]
fn rejects_unsafe_relative_paths_in_extractor() {
    assert!(is_safe_relative_path(
        "pengj-templates/templates/common/a.txt"
    ));
    assert!(is_safe_relative_path("./bin/tool"));
    assert!(!is_safe_relative_path("../escape.sh"));
    assert!(!is_safe_relative_path("sub/../../escape.sh"));
    assert!(!is_safe_relative_path("/etc/passwd"));
    assert!(!is_safe_relative_path("C:\\Windows\\system32\\cmd.exe"));
    assert!(!is_safe_relative_path(""));

    let tmp = TestTempDir::new("unsafe-path");
    let payload = b"evil-archive".to_vec();
    let hash = sha256_hex(&payload);
    let release = ReleaseMetadata::github("pengjiaxusz/demo", "v1.1.0", false).expect("release");
    let source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{hash}  demo.tar.gz\n").into_bytes(),
        )
        .with_asset(release.asset_url("demo.tar.gz"), payload);
    let extractor = MemoryArchiveExtractor::new().with_file("../outside", b"pwned".to_vec());

    let engine = UpdaterEngine::new(source, extractor);
    let config = UpdateConfig::new(
        "pengjiaxusz/demo",
        "1.0.0",
        "demo.tar.gz",
        InstallLayout::SingleBinary {
            install_dir: tmp.path().to_path_buf(),
            binary_name: String::from("demo"),
            bundle_subdir: None,
            raw_binary_asset: false,
        },
    );
    let err = engine
        .update(&config)
        .expect_err("must reject path traversal");
    assert!(matches!(err, UpdateError::UnsafePath(_)));
}

#[test]
fn single_binary_raw_and_archived_layouts_and_old_backup_cleanup() {
    let tmp = TestTempDir::new("single-bin");
    let install_dir = tmp.path();
    fs::write(install_dir.join("bque"), b"old-bque-v0.1.0").expect("write old binary");
    // 预埋两类历史残留备份与一个无关文件，验证清理边界
    fs::write(install_dir.join("bque.old"), b"stale-1").expect("write .old backup");
    fs::write(install_dir.join("bque.old-99999-0"), b"stale-2").expect("write .old-pid backup");
    fs::write(install_dir.join("keep-me.txt"), b"keep").expect("write unrelated file");

    let raw_payload = b"new-bque-v0.2.0".to_vec();
    let raw_hash = sha256_hex(&raw_payload);
    let release = ReleaseMetadata::github("pengjiaxusz/bque", "v0.2.0", false).expect("release");
    let source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{raw_hash}  bque-linux-x86_64\n").into_bytes(),
        )
        .with_asset(release.asset_url("bque-linux-x86_64"), raw_payload);

    let engine = UpdaterEngine::new(source, MemoryArchiveExtractor::new());
    let config = UpdateConfig::new(
        "pengjiaxusz/bque",
        "0.1.0",
        "bque-linux-x86_64",
        InstallLayout::SingleBinary {
            install_dir: install_dir.to_path_buf(),
            binary_name: String::from("bque"),
            bundle_subdir: None,
            raw_binary_asset: true,
        },
    );

    let report = engine
        .update(&config)
        .expect("raw single binary update succeeds");
    assert!(!report.skipped_up_to_date);
    assert_eq!(report.cleaned_backups, 2);
    assert_eq!(report.sha256.as_deref(), Some(raw_hash.as_str()));
    assert_eq!(
        fs::read(install_dir.join("bque")).expect("read updated binary"),
        b"new-bque-v0.2.0"
    );
    assert!(!install_dir.join("bque.old").exists());
    assert!(!install_dir.join("bque.old-99999-0").exists());
    assert!(install_dir.join("keep-me.txt").exists());
    assert_eq!(cleanup_old_backups(install_dir, "bque"), 0);
}

#[test]
fn dual_binary_atomic_swap_and_tampered_checksum_rejection() {
    let tmp = TestTempDir::new("dual-bin");
    let install_dir = tmp.path();
    fs::write(install_dir.join("pengj-env"), b"old-cli").expect("write old cli");
    fs::write(install_dir.join("pengj-env-gui"), b"old-gui").expect("write old gui");

    let archive_bytes = b"dual-binary-archive-v0.3.0".to_vec();
    let archive_hash = sha256_hex(&archive_bytes);
    let release =
        ReleaseMetadata::github("pengjiaxusz/pengj-env", "v0.3.0", false).expect("release");

    // 1. 先验证被篡改的归档被拒绝且旧双二进制毫发无损
    let tampered_source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{}  pengj-env-linux-x86_64.tar.gz\n", "0".repeat(64)).into_bytes(),
        )
        .with_asset(
            release.asset_url("pengj-env-linux-x86_64.tar.gz"),
            b"corrupted-bytes".to_vec(),
        );
    let extractor = MemoryArchiveExtractor::new()
        .with_file("pengj-env/pengj-env", b"new-cli-v0.3.0".to_vec())
        .with_file("pengj-env/pengj-env-gui", b"new-gui-v0.3.0".to_vec());

    let layout = InstallLayout::DualBinary {
        install_dir: install_dir.to_path_buf(),
        primary_binary: String::from("pengj-env"),
        secondary_binary: String::from("pengj-env-gui"),
        bundle_subdir: Some(String::from("pengj-env")),
    };
    let config = UpdateConfig::new(
        "pengjiaxusz/pengj-env",
        "0.2.0",
        "pengj-env-linux-x86_64.tar.gz",
        layout.clone(),
    );

    let err = UpdaterEngine::new(tampered_source, extractor.clone())
        .update(&config)
        .expect_err("tampered package must fail");
    assert!(matches!(err, UpdateError::ChecksumMismatch { .. }));
    assert_eq!(fs::read(install_dir.join("pengj-env")).unwrap(), b"old-cli");
    assert_eq!(
        fs::read(install_dir.join("pengj-env-gui")).unwrap(),
        b"old-gui"
    );

    // 2. 验证校验通过后双二进制同步原子替换成功
    let good_source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{archive_hash}  pengj-env-linux-x86_64.tar.gz\n").into_bytes(),
        )
        .with_asset(
            release.asset_url("pengj-env-linux-x86_64.tar.gz"),
            archive_bytes,
        );
    let report = UpdaterEngine::new(good_source, extractor)
        .update(&config)
        .expect("dual binary update succeeds");
    assert_eq!(report.replaced_paths.len(), 2);
    assert_eq!(
        fs::read(install_dir.join("pengj-env")).unwrap(),
        b"new-cli-v0.3.0"
    );
    assert_eq!(
        fs::read(install_dir.join("pengj-env-gui")).unwrap(),
        b"new-gui-v0.3.0"
    );
}

#[test]
fn binary_with_assets_atomic_switch_and_missing_assets_abort() {
    let tmp = TestTempDir::new("bin-with-assets");
    let root = tmp.path();
    fs::create_dir_all(root.join("bin")).expect("create bin dir");
    fs::create_dir_all(root.join("templates/common")).expect("create old templates dir");
    fs::write(root.join("bin/pengj-templates-cli"), b"old-cli-v0.96").expect("write old cli");
    fs::write(root.join("templates/common/version.txt"), b"v0.96").expect("write old template");
    fs::write(root.join("templates/common/obsolete.txt"), b"remove-me")
        .expect("write obsolete template");

    let archive = b"templates-bundle-v0.97".to_vec();
    let hash = sha256_hex(&archive);
    let release =
        ReleaseMetadata::github("pengjiaxusz/pengj-templates", "v0.97.0", false).expect("release");
    let source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{hash}  pengj-templates-cli-linux-x86_64.tar.gz\n").into_bytes(),
        )
        .with_asset(
            release.asset_url("pengj-templates-cli-linux-x86_64.tar.gz"),
            archive,
        );

    let layout = InstallLayout::BinaryWithAssets {
        install_root: root.to_path_buf(),
        binary_rel_path: PathBuf::from("bin/pengj-templates-cli"),
        binary_name: String::from("pengj-templates-cli"),
        assets_dir_name: String::from("templates"),
        bundle_subdir: Some(String::from("pengj-templates")),
    };
    let config = UpdateConfig::new(
        "pengjiaxusz/pengj-templates",
        "0.96.0",
        "pengj-templates-cli-linux-x86_64.tar.gz",
        layout,
    );

    // 缺失 templates 目录时必须拒绝半升级
    let incomplete_extractor = MemoryArchiveExtractor::new()
        .with_file("pengj-templates/pengj-templates-cli", b"new-cli".to_vec());
    let err = UpdaterEngine::new(source.clone(), incomplete_extractor)
        .update(&config)
        .expect_err("missing assets dir must fail");
    assert!(matches!(err, UpdateError::MissingArtifact(_)));
    assert_eq!(
        fs::read(root.join("bin/pengj-templates-cli")).unwrap(),
        b"old-cli-v0.96"
    );

    // 完整包应原子切换可执行文件与 templates/ 目录（且移除过时模板文件）
    let full_extractor = MemoryArchiveExtractor::new()
        .with_file(
            "pengj-templates/pengj-templates-cli",
            b"new-cli-v0.97".to_vec(),
        )
        .with_file(
            "pengj-templates/templates/common/version.txt",
            b"v0.97".to_vec(),
        );
    let report = UpdaterEngine::new(source, full_extractor)
        .update(&config)
        .expect("binary with assets update succeeds");
    assert_eq!(report.replaced_paths.len(), 2);
    assert_eq!(
        fs::read(root.join("bin/pengj-templates-cli")).unwrap(),
        b"new-cli-v0.97"
    );
    assert_eq!(
        fs::read(root.join("templates/common/version.txt")).unwrap(),
        b"v0.97"
    );
    assert!(!root.join("templates/common/obsolete.txt").exists());
}

#[test]
fn external_updater_layout_stages_verified_package_and_builds_handoff_args() {
    let tmp = TestTempDir::new("external-updater");
    let target_dir = tmp.path().join("app");
    let staging_dir = tmp.path().join("staging");
    fs::create_dir_all(&target_dir).expect("create target dir");

    let payload = b"dunting-desktop-package-v1.2.0".to_vec();
    let hash = sha256_hex(&payload);
    let release =
        ReleaseMetadata::github("DuntingProject/dunting", "v1.2.0", false).expect("release");
    let source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{hash}  dunting-windows-x86_64.zip\n").into_bytes(),
        )
        .with_asset(
            release.asset_url("dunting-windows-x86_64.zip"),
            payload.clone(),
        );

    let updater_bin = target_dir.join("dunting-updater.exe");
    let relaunch_exe = target_dir.join("dunting.exe");
    let config = UpdateConfig::new(
        "DuntingProject/dunting",
        "1.1.0",
        "dunting-windows-x86_64.zip",
        InstallLayout::ExternalUpdater(ExternalUpdaterSpec {
            updater_binary: updater_bin.clone(),
            target_dir: target_dir.clone(),
            relaunch_exe: relaunch_exe.clone(),
            wait_pid: 4242,
            staging_dir: Some(staging_dir.clone()),
            extra_args: vec![String::from("--silent")],
        }),
    );

    let report = UpdaterEngine::new(source, MemoryArchiveExtractor::new())
        .update(&config)
        .expect("external updater handoff succeeds");
    let handoff = report.external_handoff.expect("handoff contract present");
    assert_eq!(handoff.updater_binary, updater_bin);
    assert_eq!(handoff.expected_sha256, hash);
    assert_eq!(
        fs::read(&handoff.package_path).expect("read staged pkg"),
        payload
    );
    assert_eq!(handoff.args[0], "--wait-pid");
    assert_eq!(handoff.args[1], "4242");
    assert_eq!(handoff.args[2], "--package");
    assert_eq!(handoff.args[4], "--target-dir");
    assert_eq!(handoff.args[6], "--relaunch");
    assert_eq!(handoff.args[8], "--expected-sha256");
    assert_eq!(handoff.args[9], hash);
    assert_eq!(handoff.args[10], "--silent");
}

#[cfg(unix)]
#[test]
fn mid_flight_swap_failure_automatically_rolls_back_previous_entries() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TestTempDir::new("rollback");
    let root = tmp.path();
    let bin_dir = root.join("bin");
    let locked_parent = root.join("locked");
    fs::create_dir_all(&bin_dir).expect("create bin dir");
    fs::create_dir_all(locked_parent.join("templates")).expect("create protected assets dir");
    fs::write(bin_dir.join("tool"), b"original-v1-binary").expect("write old binary");
    fs::write(
        locked_parent.join("templates/data.txt"),
        b"original-v1-assets",
    )
    .expect("write old assets");

    // 锁定父目录为只读，使第二步替换资源目录时必定失败，从而验证第一步已替换的二进制自动回滚
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o555)).expect("lock dir");

    let archive = b"bundle-v2".to_vec();
    let hash = sha256_hex(&archive);
    let release = ReleaseMetadata::github("pengjiaxusz/demo", "v2.0.0", false).expect("release");
    let source = MemoryReleaseSource::new()
        .with_release(release.clone())
        .with_asset(
            release.asset_url(CHECKSUM_MANIFEST_NAME),
            format!("{hash}  demo.tar.gz\n").into_bytes(),
        )
        .with_asset(release.asset_url("demo.tar.gz"), archive);
    let extractor = MemoryArchiveExtractor::new()
        .with_file("tool", b"new-v2-binary".to_vec())
        .with_file("locked/templates/data.txt", b"new-v2-assets".to_vec());

    let config = UpdateConfig::new(
        "pengjiaxusz/demo",
        "1.0.0",
        "demo.tar.gz",
        InstallLayout::BinaryWithAssets {
            install_root: root.to_path_buf(),
            binary_rel_path: PathBuf::from("bin/tool"),
            binary_name: String::from("tool"),
            assets_dir_name: String::from("locked/templates"),
            bundle_subdir: None,
        },
    );

    let err = UpdaterEngine::new(source, extractor)
        .update(&config)
        .expect_err("second swap failure must return InstallFailed");

    // 恢复权限以便断言读取与析构清理
    let _ = fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o755));

    match err {
        UpdateError::InstallFailed { rolled_back, .. } => {
            assert!(rolled_back, "must roll back previously swapped binary");
        }
        other => panic!("expected InstallFailed, got: {other:?}"),
    }

    // 核心断言：第一步被替换过的二进制已自动恢复为旧版本内容
    assert_eq!(
        fs::read(bin_dir.join("tool")).expect("read rolled-back binary"),
        b"original-v1-binary"
    );
    assert_eq!(
        fs::read(locked_parent.join("templates/data.txt")).expect("read preserved assets"),
        b"original-v1-assets"
    );
}

#[test]
fn check_dry_run_and_up_to_date_short_circuit() {
    let tmp = TestTempDir::new("check-dry-run");
    let release = ReleaseMetadata::github("pengjiaxusz/demo", "v1.5.0", false).expect("release");
    let source = MemoryReleaseSource::new().with_release(release);
    let engine = UpdaterEngine::new(source, MemoryArchiveExtractor::new());

    let check = engine
        .check("pengjiaxusz/demo", "1.4.0", &VersionPolicy::stable())
        .expect("check for update");
    assert!(check.update_available);
    assert_eq!(check.latest, "1.5.0");
    assert_eq!(check.latest_tag, "v1.5.0");

    // 已是最新时直接跳过，不触发任何下载
    let up_to_date_cfg = UpdateConfig::new(
        "pengjiaxusz/demo",
        "1.5.0",
        "demo.tar.gz",
        InstallLayout::SingleBinary {
            install_dir: tmp.path().to_path_buf(),
            binary_name: String::from("demo"),
            bundle_subdir: None,
            raw_binary_asset: false,
        },
    );
    let skipped = engine.update(&up_to_date_cfg).expect("up-to-date skip");
    assert!(skipped.skipped_up_to_date);
    assert!(skipped.replaced_paths.is_empty());

    // 演习模式返回计划路径且不触发下载
    let mut dry_cfg = up_to_date_cfg;
    dry_cfg.current_version = String::from("1.0.0");
    dry_cfg.dry_run = true;
    let dry = engine.update(&dry_cfg).expect("dry-run succeeds");
    assert!(dry.dry_run);
    assert!(!dry.skipped_up_to_date);
    assert_eq!(dry.replaced_paths, vec![tmp.path().join("demo")]);

    // 平台坐标工具基本验证
    let target = PlatformTarget::current().expect("detect current target");
    assert!(
        target
            .asset_name("pengj-updater")
            .starts_with("pengj-updater-")
    );
}

#[test]
fn asset_verified_dual_channel_skips_draft_and_unready_platform_releases() {
    assert_eq!(ReleaseChannel::Preview, ReleaseChannel::Prerelease);

    let draft_release = ReleaseMetadata::github("unbound-ui/demo", "v2.0.0", false)
        .expect("draft")
        .with_draft(true)
        .with_asset(ReleaseAsset::new(
            "update-manifest-linux-x64.json",
            "https://github.com/unbound-ui/demo/releases/download/v2.0.0/update-manifest-linux-x64.json",
            128,
        ));
    let preview_win_only = ReleaseMetadata::github("unbound-ui/demo", "v1.3.0-rc.1", true)
        .expect("preview")
        .with_asset(ReleaseAsset::new(
            "update-manifest-windows-x64.json",
            "https://github.com/unbound-ui/demo/releases/download/v1.3.0-rc.1/update-manifest-windows-x64.json",
            256,
        ));
    let stable_both = ReleaseMetadata::github("unbound-ui/demo", "v1.2.0", false)
        .expect("stable")
        .with_asset(ReleaseAsset::new(
            "update-manifest-windows-x64.json",
            "https://github.com/unbound-ui/demo/releases/download/v1.2.0/update-manifest-windows-x64.json",
            200,
        ))
        .with_asset(ReleaseAsset::new(
            "update-manifest-linux-x64.json",
            "https://github.com/unbound-ui/demo/releases/download/v1.2.0/update-manifest-linux-x64.json",
            200,
        ));

    let source = MemoryReleaseSource::new()
        .with_release(draft_release)
        .with_release(preview_win_only)
        .with_release(stable_both);
    let engine = UpdaterEngine::new(source, MemoryArchiveExtractor::new());

    // Windows 在 Preview 通道可正常发现 v1.3.0-rc.1
    let win_report = engine
        .check_with_required_assets(
            "unbound-ui/demo",
            "1.2.0",
            &VersionPolicy::preview(),
            &["update-manifest-windows-x64.json"],
        )
        .expect("windows check");
    assert!(win_report.update_available);
    assert_eq!(win_report.latest_tag, "v1.3.0-rc.1");
    assert!(win_report.prerelease);

    // Linux 在 Preview 通道因 v1.3.0-rc.1 缺资产，跳过后最高就绪版本为 v1.2.0，静默返回无更新且绝不报错
    let linux_ready = engine
        .find_ready_release(
            "unbound-ui/demo",
            "1.2.0",
            &VersionPolicy::preview(),
            &["update-manifest-linux-x64.json"],
        )
        .expect("linux find_ready_release");
    assert!(linux_ready.is_none());

    let linux_report = engine
        .check_with_required_assets(
            "unbound-ui/demo",
            "1.2.0",
            &VersionPolicy::preview(),
            &["update-manifest-linux-x64.json"],
        )
        .expect("linux check");
    assert!(!linux_report.update_available);

    // Stable 通道忽略 Preview（v1.3.0-rc.1）与草稿（v2.0.0），对 1.1.0 仅选中 v1.2.0
    let stable_report = engine
        .check_with_required_assets(
            "unbound-ui/demo",
            "1.1.0",
            &VersionPolicy::stable(),
            &["update-manifest-windows-x64.json"],
        )
        .expect("stable check");
    assert!(stable_report.update_available);
    assert_eq!(stable_report.latest_tag, "v1.2.0");
    assert!(!stable_report.prerelease);
}

/// 确定性离线验签测试桩：以载荷 SHA-256 重复两次构成 128 位十六进制测试签名。
struct Sha256TestVerifier;

impl Sha256TestVerifier {
    fn sign_hex(payload: &[u8]) -> String {
        let digest = sha256_hex(payload);
        format!("{digest}{digest}")
    }
}

impl ManifestSignatureVerifier for Sha256TestVerifier {
    fn verify(&self, canonical_payload: &[u8], signature_hex: &str) -> UpdateResult<()> {
        let expected = Self::sign_hex(canonical_payload);
        if signature_hex.trim().eq_ignore_ascii_case(&expected) {
            Ok(())
        } else {
            Err(UpdateError::Signature(String::from("signature mismatch")))
        }
    }
}

fn sample_channel_index() -> ChannelIndex {
    let mut stable_assets = BTreeMap::new();
    stable_assets.insert(
        String::from("linux-x64"),
        ChannelPlatformAsset {
            platform: String::from("linux-x64"),
            manifest_url: String::from(
                "https://github.com/unbound-ui/demo/releases/download/v1.2.0/update-manifest-linux-x64.json",
            ),
            manifest_sha256: Some(sha256_hex(b"stable-linux-manifest")),
            manifest_size: Some(2048),
            asset_base_url: Some(String::from(
                "https://github.com/unbound-ui/demo/releases/download/v1.2.0",
            )),
        },
    );

    let mut preview_assets = BTreeMap::new();
    preview_assets.insert(
        String::from("windows-x64"),
        ChannelPlatformAsset {
            platform: String::from("windows-x64"),
            manifest_url: String::from(
                "https://github.com/unbound-ui/demo/releases/download/v1.3.0-rc.1/update-manifest-windows-x64.json",
            ),
            manifest_sha256: Some(sha256_hex(b"preview-win-manifest")),
            manifest_size: Some(4096),
            asset_base_url: Some(String::from(
                "https://github.com/unbound-ui/demo/releases/download/v1.3.0-rc.1",
            )),
        },
    );

    let mut channels = BTreeMap::new();
    channels.insert(
        String::from("stable"),
        ChannelEntry {
            channel: ReleaseChannel::Stable,
            tag: String::from("v1.2.0"),
            version: String::from("1.2.0"),
            prerelease: false,
            published_at: Some(String::from("2026-12-01T00:00:00Z")),
            release_url: Some(String::from(
                "https://github.com/unbound-ui/demo/releases/tag/v1.2.0",
            )),
            assets: stable_assets,
        },
    );
    channels.insert(
        String::from("preview"),
        ChannelEntry {
            channel: ReleaseChannel::Preview,
            tag: String::from("v1.3.0-rc.1"),
            version: String::from("1.3.0-rc.1"),
            prerelease: true,
            published_at: Some(String::from("2026-12-10T00:00:00Z")),
            release_url: Some(String::from(
                "https://github.com/unbound-ui/demo/releases/tag/v1.3.0-rc.1",
            )),
            assets: preview_assets,
        },
    );

    ChannelIndex {
        schema_version: CHANNEL_INDEX_SCHEMA_VERSION,
        repo: String::from("unbound-ui/demo"),
        sequence: 42,
        generated_at: String::from("2026-12-20T00:00:00Z"),
        channels,
        signature_ed25519_hex: None,
    }
}

#[test]
fn channel_index_roundtrips_and_verifies_canonical_signature() {
    assert_eq!(CHANNEL_INDEX_FILENAME, "update-channels.json");
    let mut index = sample_channel_index();
    let payload = index.canonical_signing_bytes();
    index.signature_ed25519_hex = Some(Sha256TestVerifier::sign_hex(&payload));

    let json = index.to_json_pretty();
    let verified =
        parse_and_verify_channel_index(&json, &Sha256TestVerifier).expect("verify channel index");
    assert_eq!(verified, index);
    assert_eq!(verified.canonical_signing_bytes(), payload);
    assert_eq!(verified.stable().expect("stable").tag, "v1.2.0");
    assert_eq!(verified.preview().expect("preview").tag, "v1.3.0-rc.1");
    assert!(
        verified
            .stable()
            .expect("stable")
            .find_platform_asset("linux-x64")
            .is_some()
    );
    assert_eq!(
        verified
            .preview()
            .expect("preview")
            .semver()
            .expect("preview semver")
            .to_version_string(),
        "1.3.0-rc.1"
    );
}

#[test]
fn channel_index_rejects_tampered_missing_and_invalid_fields() {
    let mut index = sample_channel_index();
    let sig = Sha256TestVerifier::sign_hex(&index.canonical_signing_bytes());
    index.signature_ed25519_hex = Some(sig);

    // 1. 篡改 sequence 字段后验签必须失败
    let tampered_json = index.to_json_pretty().replace("42", "41");
    assert!(matches!(
        parse_and_verify_channel_index(&tampered_json, &Sha256TestVerifier),
        Err(UpdateError::Signature(_))
    ));

    // 2. 缺失签名必须 Fail-Closed 拒绝
    let unsigned_json = sample_channel_index().to_json_pretty();
    assert!(matches!(
        parse_and_verify_channel_index(&unsigned_json, &Sha256TestVerifier),
        Err(UpdateError::Signature(_))
    ));

    // 3. 签名格式非法必须拒绝
    let bad_sig_json = index
        .to_json_pretty()
        .replace(index.signature_ed25519_hex.as_deref().unwrap(), "not-hex");
    assert!(matches!(
        ChannelIndex::from_json(&bad_sig_json),
        Err(UpdateError::Signature(_))
    ));

    // 4. HTML 与非 JSON 必须拒绝
    assert!(matches!(
        ChannelIndex::from_json("<!DOCTYPE html><html><body>blocked</body></html>"),
        Err(UpdateError::InvalidManifest(_))
    ));
    assert!(matches!(
        ChannelIndex::from_json("plain text gateway error"),
        Err(UpdateError::InvalidManifest(_))
    ));

    // 5. 缺少必填字段（sequence / repo / generated_at / channels / manifest_url）必须拒绝
    let missing_sequence = r#"{
        "schema_version": 1,
        "repo": "unbound-ui/demo",
        "generated_at": "2026-12-20T00:00:00Z",
        "channels": {}
    }"#;
    assert!(matches!(
        ChannelIndex::from_json(missing_sequence),
        Err(UpdateError::InvalidManifest(_))
    ));

    let missing_manifest_url = r#"{
        "schema_version": 1,
        "repo": "unbound-ui/demo",
        "sequence": 1,
        "generated_at": "2026-12-20T00:00:00Z",
        "channels": {
            "stable": {
                "tag": "v1.0.0",
                "version": "1.0.0",
                "prerelease": false,
                "assets": {
                    "linux-x64": {}
                }
            }
        }
    }"#;
    assert!(matches!(
        ChannelIndex::from_json(missing_manifest_url),
        Err(UpdateError::InvalidManifest(_))
    ));

    // 6. stable 通道不允许预发布版本
    let prerelease_in_stable = r#"{
        "schema_version": 1,
        "repo": "unbound-ui/demo",
        "sequence": 2,
        "generated_at": "2026-12-20T00:00:00Z",
        "channels": {
            "stable": {
                "tag": "v1.1.0-rc.1",
                "version": "1.1.0-rc.1",
                "prerelease": true,
                "assets": {}
            }
        }
    }"#;
    assert!(matches!(
        ChannelIndex::from_json(prerelease_in_stable),
        Err(UpdateError::InvalidManifest(_))
    ));

    // 7. 未知 schema_version 与非法 SHA-256 摘要必须拒绝
    let bad_schema = r#"{
        "schema_version": 99,
        "repo": "unbound-ui/demo",
        "sequence": 1,
        "generated_at": "2026-12-20T00:00:00Z",
        "channels": {}
    }"#;
    assert!(matches!(
        ChannelIndex::from_json(bad_schema),
        Err(UpdateError::InvalidManifest(_))
    ));

    let bad_sha = r#"{
        "schema_version": 1,
        "repo": "unbound-ui/demo",
        "sequence": 1,
        "generated_at": "2026-12-20T00:00:00Z",
        "channels": {
            "stable": {
                "tag": "v1.0.0",
                "version": "1.0.0",
                "prerelease": false,
                "assets": {
                    "linux-x64": {
                        "manifest_url": "https://example.com/update-manifest-linux-x64.json",
                        "manifest_sha256": "deadbeef"
                    }
                }
            }
        }
    }"#;
    assert!(matches!(
        ChannelIndex::from_json(bad_sha),
        Err(UpdateError::InvalidManifest(_))
    ));
}

#[test]
fn releases_json_parser_surfaces_explicit_errors_for_invalid_payloads() {
    let valid = r#"[
        {
            "tag_name": "v1.0.0",
            "draft": false,
            "prerelease": false,
            "assets": []
        }
    ]"#;
    let parsed = parse_github_releases_json("unbound-ui/demo", valid).expect("valid releases");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].tag, "v1.0.0");

    assert!(
        parse_github_releases_json("unbound-ui/demo", "[]")
            .expect("empty releases array")
            .is_empty()
    );
    assert!(matches!(
        parse_github_releases_json("unbound-ui/demo", "<html>error</html>"),
        Err(UpdateError::InvalidManifest(_))
    ));
    assert!(matches!(
        parse_github_releases_json("unbound-ui/demo", "not json"),
        Err(UpdateError::InvalidManifest(_))
    ));
    assert!(matches!(
        parse_github_releases_json(
            "unbound-ui/demo",
            r#"{"message":"API rate limit exceeded"}"#
        ),
        Err(UpdateError::InvalidManifest(_))
    ));
}

