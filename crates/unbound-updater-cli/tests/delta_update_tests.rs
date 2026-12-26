use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use unbound_updater_core::{
    DEFAULT_PATCH_THRESHOLD, DELTA_ALGORITHM_V1, FileReplacement, ManifestSignatureVerifier,
    MemoryReleaseSource, PackManifestOptions, PlanAction, UpdateError, UpdateManifest,
    UpdateResult, apply_delta, apply_file_transaction, apply_manifest_update, compress_bytes,
    generate_delta, pack_manifest, plan_update, sha256_hex, verify_manifest_assets,
};

static DELTA_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = DELTA_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pengj-updater-delta-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn deterministic_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut state = seed;
    for _ in 0..len {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push((state >> 32) as u8);
    }
    out
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(full, bytes).expect("write test file");
}

#[test]
fn pack_manifest_reuses_immutable_urls_generates_deltas_and_detects_removals() {
    let tmp = TempDir::new("pack-reuse");
    let v1_root = tmp.path().join("v1-root");
    let v2_root = tmp.path().join("v2-root");
    let v1_out = tmp.path().join("v1-out");
    let v2_out = tmp.path().join("v2-out");

    let runtime_blob = deterministic_bytes(0xAA01, 32_768);
    let app_v1 = deterministic_bytes(0xBB01, 40_960);
    let mut app_v2 = Vec::with_capacity(app_v1.len() + 128);
    app_v2.extend_from_slice(&app_v1[..12_000]);
    app_v2.extend_from_slice(&[0x55; 128]);
    app_v2.extend_from_slice(&app_v1[12_000..]);
    app_v2[2_000] = app_v2[2_000].wrapping_add(7);

    let random_v1 = deterministic_bytes(0xCC01, 8_192);
    let random_v2 = deterministic_bytes(0xDD02, 8_192);

    write_file(&v1_root, "runtime/libcore.so", &runtime_blob);
    write_file(&v1_root, "bin/app", &app_v1);
    write_file(&v1_root, "bin/volatile.bin", &random_v1);
    write_file(&v1_root, "legacy/deprecated.dat", b"remove-in-v2");

    write_file(&v2_root, "runtime/libcore.so", &runtime_blob);
    write_file(&v2_root, "bin/app", &app_v2);
    write_file(&v2_root, "bin/volatile.bin", &random_v2);
    write_file(&v2_root, "assets/icon.bin", b"new-icon-v2");

    let v1_opts = PackManifestOptions {
        root_dir: v1_root.clone(),
        version: String::from("1.0.0"),
        channel: String::from("stable"),
        platform: String::from("linux-x64"),
        asset_base_url: String::from("https://example.invalid/releases/v1.0.0"),
        immutable_components: vec![String::from("runtime")],
        out_dir: v1_out.clone(),
        out_manifest: v1_out.join("update-manifest.json"),
        ..PackManifestOptions::default()
    };
    let v1_report = pack_manifest(&v1_opts).expect("pack v1 manifest");
    assert_eq!(v1_report.reused_files, 0);
    assert_eq!(v1_report.emitted_files, 4);
    assert_eq!(v1_report.emitted_deltas, 0);

    let v2_opts = PackManifestOptions {
        root_dir: v2_root.clone(),
        version: String::from("1.1.0"),
        channel: String::from("stable"),
        platform: String::from("linux-x64"),
        asset_base_url: String::from("https://example.invalid/releases/v1.1.0"),
        immutable_components: vec![String::from("runtime")],
        prev_manifests: vec![v1_report.manifest_path.clone()],
        prev_dirs: vec![v1_root.clone()],
        patch_threshold: DEFAULT_PATCH_THRESHOLD,
        out_dir: v2_out.clone(),
        out_manifest: v2_out.join("update-manifest.json"),
        ..PackManifestOptions::default()
    };
    let v2_report = pack_manifest(&v2_opts).expect("pack v2 manifest");

    assert_eq!(v2_report.reused_files, 1);
    assert_eq!(v2_report.emitted_files, 3);
    assert_eq!(v2_report.emitted_deltas, 1);
    assert_eq!(v2_report.omitted_deltas, 1);
    assert_eq!(v2_report.removed_files, 1);

    let runtime_entry = v2_report
        .manifest
        .files
        .iter()
        .find(|f| f.path == "runtime/libcore.so")
        .expect("runtime entry");
    assert!(
        runtime_entry
            .archive_url
            .starts_with("https://example.invalid/releases/v1.0.0/")
    );

    assert_eq!(v2_report.manifest.deltas.len(), 1);
    let app_delta = &v2_report.manifest.deltas[0];
    assert_eq!(app_delta.target_path, "bin/app");
    assert_eq!(app_delta.from_version, "1.0.0");
    assert_eq!(app_delta.algorithm, DELTA_ALGORITHM_V1);
    assert!(app_delta.patch_size < (app_v2.len() as u64) / 10);

    assert_eq!(
        v2_report.manifest.removed_files,
        vec![String::from("legacy/deprecated.dat")]
    );

    let checked = verify_manifest_assets(&v2_report.manifest, &v2_out).expect("verify v2 assets");
    assert_eq!(checked, 4);

    let reparsed =
        UpdateManifest::from_json(&v2_report.manifest.to_json_pretty()).expect("roundtrip json");
    assert_eq!(reparsed, v2_report.manifest);
}

#[test]
fn apply_manifest_update_supports_delta_skip_remove_and_automatic_fallback() {
    let tmp = TempDir::new("apply-delta");
    let v1_root = tmp.path().join("v1");
    let v2_root = tmp.path().join("v2");
    let v1_out = tmp.path().join("v1-out");
    let v2_out = tmp.path().join("v2-out");

    let runtime_blob = deterministic_bytes(0x1010, 24_576);
    let app_v1 = deterministic_bytes(0x2020, 32_768);
    let mut app_v2 = app_v1.clone();
    app_v2[1024..1040].copy_from_slice(b"PATCHED_V2_BYTES");

    write_file(&v1_root, "runtime/engine.bin", &runtime_blob);
    write_file(&v1_root, "bin/app", &app_v1);
    write_file(&v1_root, "old/obsolete.txt", b"bye");

    write_file(&v2_root, "runtime/engine.bin", &runtime_blob);
    write_file(&v2_root, "bin/app", &app_v2);
    write_file(&v2_root, "assets/readme.txt", b"hello-v2");

    let v1_rep = pack_manifest(&PackManifestOptions {
        root_dir: v1_root.clone(),
        version: String::from("1.0.0"),
        platform: String::from("linux-x64"),
        asset_base_url: String::from("https://cdn.invalid/v1"),
        immutable_components: vec![String::from("runtime")],
        compression: String::from("lz"),
        out_dir: v1_out.clone(),
        out_manifest: v1_out.join("update-manifest.json"),
        ..PackManifestOptions::default()
    })
    .expect("pack v1");

    let v2_rep = pack_manifest(&PackManifestOptions {
        root_dir: v2_root.clone(),
        version: String::from("1.1.0"),
        platform: String::from("linux-x64"),
        asset_base_url: String::from("https://cdn.invalid/v2"),
        immutable_components: vec![String::from("runtime")],
        prev_manifests: vec![v1_rep.manifest_path.clone()],
        prev_dirs: vec![v1_root.clone()],
        compression: String::from("lz"),
        out_dir: v2_out.clone(),
        out_manifest: v2_out.join("update-manifest.json"),
        ..PackManifestOptions::default()
    })
    .expect("pack v2");

    let mut source = MemoryReleaseSource::new();
    for entry in fs::read_dir(&v2_out).expect("read v2_out") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "update-manifest.json" {
            continue;
        }
        let bytes = fs::read(entry.path()).expect("read asset");
        source = source.with_asset(format!("https://cdn.invalid/v2/{name}"), bytes);
    }

    let client_a = tmp.path().join("client-normal");
    write_file(&client_a, "runtime/engine.bin", &runtime_blob);
    write_file(&client_a, "bin/app", &app_v1);
    write_file(&client_a, "old/obsolete.txt", b"bye");

    let plan = plan_update(&client_a, &v2_rep.manifest, Some("1.0.0")).expect("plan");
    assert_eq!(plan.summary.skip_count, 1);
    assert_eq!(plan.summary.delta_count, 1);
    assert_eq!(plan.summary.download_full_count, 1);
    assert_eq!(plan.summary.remove_count, 1);
    assert!(plan.summary.savings_ratio > 0.5);

    let applied = apply_manifest_update(&source, &client_a, &v2_rep.manifest, Some("1.0.0"))
        .expect("apply delta update");
    assert_eq!(applied.skipped_paths, vec!["runtime/engine.bin"]);
    assert_eq!(applied.delta_applied_paths, vec!["bin/app"]);
    assert_eq!(applied.full_downloaded_paths, vec!["assets/readme.txt"]);
    assert!(applied.fallback_to_full_paths.is_empty());
    assert_eq!(applied.removed_paths, vec!["old/obsolete.txt"]);
    assert_eq!(
        fs::read(client_a.join("bin/app")).expect("read app"),
        app_v2
    );
    assert!(!client_a.join("old/obsolete.txt").exists());
    assert_eq!(
        fs::read(client_a.join("assets/readme.txt")).expect("read new asset"),
        b"hello-v2"
    );

    let client_b = tmp.path().join("client-tampered-base");
    write_file(&client_b, "runtime/engine.bin", &runtime_blob);
    write_file(&client_b, "bin/app", b"corrupted-local-baseline");

    let plan_b = plan_update(&client_b, &v2_rep.manifest, Some("1.0.0")).expect("plan b");
    assert_eq!(plan_b.summary.skip_count, 1);
    assert_eq!(plan_b.summary.delta_count, 0);
    assert_eq!(plan_b.summary.download_full_count, 2);
    assert!(
        plan_b
            .actions
            .iter()
            .any(|a| matches!(a, PlanAction::DownloadFull { file } if file.path == "bin/app"))
    );
    apply_manifest_update(&source, &client_b, &v2_rep.manifest, Some("1.0.0"))
        .expect("apply tampered baseline update");
    assert_eq!(
        fs::read(client_b.join("bin/app")).expect("read app"),
        app_v2
    );

    let client_c = tmp.path().join("client-corrupted-patch");
    write_file(&client_c, "runtime/engine.bin", &runtime_blob);
    write_file(&client_c, "bin/app", &app_v1);

    let bad_patch_url = v2_rep.manifest.deltas[0].patch_url.clone();
    let corrupted_source = source.with_asset(bad_patch_url, b"corrupted-patch-bytes".to_vec());
    let report_c = apply_manifest_update(
        &corrupted_source,
        &client_c,
        &v2_rep.manifest,
        Some("1.0.0"),
    )
    .expect("fallback to full on bad patch");
    assert!(report_c.delta_applied_paths.is_empty());
    assert_eq!(report_c.fallback_to_full_paths, vec!["bin/app"]);
    assert_eq!(
        fs::read(client_c.join("bin/app")).expect("read app"),
        app_v2
    );
}

#[test]
fn atomic_file_transaction_preverifies_sha256_and_rolls_back_replacements_and_removals() {
    let tmp = TempDir::new("atomic-tx");
    let app_dir = tmp.path().join("app");
    let stage_dir = tmp.path().join("stage");
    fs::create_dir_all(&app_dir).expect("app dir");
    fs::create_dir_all(&stage_dir).expect("stage dir");

    write_file(&app_dir, "keep/a.bin", b"v1-a");
    write_file(&app_dir, "gone/b.bin", b"v1-b");
    write_file(&stage_dir, "a.bin", b"v2-a");

    let bad_rep = vec![FileReplacement {
        staged: stage_dir.join("a.bin"),
        dest: app_dir.join("keep/a.bin"),
        expected_sha256: Some("0".repeat(64)),
        executable: false,
    }];
    let err = apply_file_transaction(&bad_rep, &[app_dir.join("gone/b.bin")])
        .expect_err("must fail pre-verification");
    assert!(matches!(err, UpdateError::ChecksumMismatch { .. }));
    assert_eq!(fs::read(app_dir.join("keep/a.bin")).unwrap(), b"v1-a");
    assert_eq!(fs::read(app_dir.join("gone/b.bin")).unwrap(), b"v1-b");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let locked_dir = app_dir.join("locked");
        write_file(&app_dir, "locked/c.bin", b"v1-c");
        write_file(&stage_dir, "new.bin", b"v2-new");
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).expect("lock dir");

        let reps = vec![
            FileReplacement {
                staged: stage_dir.join("a.bin"),
                dest: app_dir.join("keep/a.bin"),
                expected_sha256: Some(sha256_hex(b"v2-a")),
                executable: false,
            },
            FileReplacement {
                staged: stage_dir.join("new.bin"),
                dest: app_dir.join("added/new.bin"),
                expected_sha256: Some(sha256_hex(b"v2-new")),
                executable: true,
            },
        ];
        let rems = vec![app_dir.join("gone/b.bin"), app_dir.join("locked/c.bin")];

        let err = apply_file_transaction(&reps, &rems).expect_err("locked removal must fail");
        let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755));

        match err {
            UpdateError::InstallFailed { rolled_back, .. } => {
                assert!(rolled_back, "all replacements and removals must roll back");
            }
            other => panic!("expected InstallFailed, got {other:?}"),
        }

        assert_eq!(fs::read(app_dir.join("keep/a.bin")).unwrap(), b"v1-a");
        assert!(!app_dir.join("added/new.bin").exists());
        assert_eq!(fs::read(app_dir.join("gone/b.bin")).unwrap(), b"v1-b");
        assert_eq!(fs::read(app_dir.join("locked/c.bin")).unwrap(), b"v1-c");
    }
}

struct MockEd25519Verifier {
    expected_sig: String,
}

impl ManifestSignatureVerifier for MockEd25519Verifier {
    fn verify(&self, canonical_payload: &[u8], signature_hex: &str) -> UpdateResult<()> {
        assert!(!canonical_payload.is_empty());
        if signature_hex.eq_ignore_ascii_case(&self.expected_sig) {
            Ok(())
        } else {
            Err(UpdateError::Signature(String::from("signature mismatch")))
        }
    }
}

#[test]
fn manifest_rejects_path_traversal_duplicates_and_supports_signature_hook() {
    let valid_hash = sha256_hex(b"ok");
    let bad_path_json = format!(
        r#"{{
            "schema_version": 1,
            "version": "1.0.0",
            "channel": "stable",
            "platform": "linux-x64",
            "published_at": "2026-12-07T00:00:00Z",
            "files": [
                {{
                    "path": "../escape.sh",
                    "sha256": "{valid_hash}",
                    "size": 2,
                    "executable": true,
                    "component": "app",
                    "archive_url": "https://example.invalid/a.bin",
                    "archive_sha256": "{valid_hash}",
                    "archive_size": 2,
                    "compression": "none"
                }}
            ],
            "deltas": [],
            "removed_files": []
        }}"#
    );
    assert!(matches!(
        UpdateManifest::from_json(&bad_path_json),
        Err(UpdateError::UnsafePath(_))
    ));

    let dup_path_json = format!(
        r#"{{
            "schema_version": 1,
            "version": "1.0.0",
            "channel": "stable",
            "platform": "linux-x64",
            "published_at": "2026-12-07T00:00:00Z",
            "files": [
                {{
                    "path": "bin/app",
                    "sha256": "{valid_hash}",
                    "size": 2,
                    "executable": true,
                    "component": "bin",
                    "archive_url": "https://example.invalid/a.bin",
                    "archive_sha256": "{valid_hash}",
                    "archive_size": 2,
                    "compression": "none"
                }},
                {{
                    "path": "./bin/app",
                    "sha256": "{valid_hash}",
                    "size": 2,
                    "executable": true,
                    "component": "bin",
                    "archive_url": "https://example.invalid/a.bin",
                    "archive_sha256": "{valid_hash}",
                    "archive_size": 2,
                    "compression": "none"
                }}
            ],
            "deltas": [],
            "removed_files": []
        }}"#
    );
    assert!(matches!(
        UpdateManifest::from_json(&dup_path_json),
        Err(UpdateError::InvalidManifest(_))
    ));

    let sig = "a".repeat(128);
    let signed_json = format!(
        r#"{{
            "schema_version": 1,
            "version": "1.0.0",
            "channel": "stable",
            "platform": "linux-x64",
            "published_at": "2026-12-07T00:00:00Z",
            "files": [
                {{
                    "path": "bin/app",
                    "sha256": "{valid_hash}",
                    "size": 2,
                    "executable": true,
                    "component": "bin",
                    "archive_url": "https://example.invalid/a.bin",
                    "archive_sha256": "{valid_hash}",
                    "archive_size": 2,
                    "compression": "none"
                }}
            ],
            "deltas": [],
            "removed_files": [],
            "signature_ed25519_hex": "{sig}"
        }}"#
    );
    let manifest = UpdateManifest::from_json(&signed_json).expect("parse signed manifest");
    let ok_verifier = MockEd25519Verifier {
        expected_sig: sig.clone(),
    };
    manifest
        .verify_signature(&ok_verifier)
        .expect("signature verification succeeds");

    let bad_verifier = MockEd25519Verifier {
        expected_sig: "b".repeat(128),
    };
    assert!(matches!(
        manifest.verify_signature(&bad_verifier),
        Err(UpdateError::Signature(_))
    ));
}

#[test]
fn cli_end_to_end_pack_verify_and_delta_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_unbound-updater");
    let tmp = TempDir::new("cli-e2e");
    let v1_root = tmp.path().join("v1");
    let v2_root = tmp.path().join("v2");
    let v1_out = tmp.path().join("out-v1");
    let v2_out = tmp.path().join("out-v2");

    let runtime_data = deterministic_bytes(0x5555, 16_384);
    let app_v1 = deterministic_bytes(0x6666, 20_480);
    let mut app_v2 = app_v1.clone();
    app_v2.extend_from_slice(b"v2-tail-extension");

    write_file(&v1_root, "runtime/shared.dat", &runtime_data);
    write_file(&v1_root, "bin/main", &app_v1);
    write_file(&v2_root, "runtime/shared.dat", &runtime_data);
    write_file(&v2_root, "bin/main", &app_v2);

    let st1 = Command::new(bin)
        .args([
            "pack-manifest",
            "--root",
            v1_root.to_str().unwrap(),
            "--version",
            "1.0.0",
            "--channel",
            "stable",
            "--platform",
            "linux-x64",
            "--asset-base-url",
            "https://example.invalid/v1.0.0",
            "--immutable-components",
            "runtime",
            "--out-dir",
            v1_out.to_str().unwrap(),
        ])
        .output()
        .expect("run pack-manifest v1");
    assert!(
        st1.status.success(),
        "pack v1 failed: {}",
        String::from_utf8_lossy(&st1.stderr)
    );

    let v1_manifest = v1_out.join("update-manifest.json");
    let v2_manifest = v2_out.join("custom-manifest.json");
    let st2 = Command::new(bin)
        .args([
            "pack-manifest",
            "--root",
            v2_root.to_str().unwrap(),
            "--version",
            "1.1.0",
            "--channel",
            "stable",
            "--platform",
            "linux-x64",
            "--asset-base-url",
            "https://example.invalid/v1.1.0",
            "--immutable-components",
            "runtime",
            "--delta-targets",
            "bin/main",
            "--prev-manifest",
            v1_manifest.to_str().unwrap(),
            "--prev-dir",
            v1_root.to_str().unwrap(),
            "--patch-threshold",
            "0.70",
            "--out-dir",
            v2_out.to_str().unwrap(),
            "--out-manifest",
            v2_manifest.to_str().unwrap(),
        ])
        .output()
        .expect("run pack-manifest v2");
    assert!(
        st2.status.success(),
        "pack v2 failed: {}",
        String::from_utf8_lossy(&st2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&st2.stdout);
    assert!(stdout2.contains("reused=1"));
    assert!(stdout2.contains("deltas=1"));

    let st3 = Command::new(bin)
        .args([
            "verify-manifest",
            "--manifest",
            v2_manifest.to_str().unwrap(),
            "--assets-dir",
            v2_out.to_str().unwrap(),
            "--app-dir",
            v1_root.to_str().unwrap(),
            "--current-version",
            "1.0.0",
        ])
        .output()
        .expect("run verify-manifest");
    assert!(
        st3.status.success(),
        "verify-manifest failed: {}",
        String::from_utf8_lossy(&st3.stderr)
    );
    let stdout3 = String::from_utf8_lossy(&st3.stdout);
    assert!(stdout3.contains("skip=1"));
    assert!(stdout3.contains("delta=1"));

    let patch_file = tmp.path().join("main.pjdelta");
    let restored_file = tmp.path().join("main-restored");
    let st4 = Command::new(bin)
        .args([
            "generate-delta",
            "--old",
            v1_root.join("bin/main").to_str().unwrap(),
            "--new",
            v2_root.join("bin/main").to_str().unwrap(),
            "--out",
            patch_file.to_str().unwrap(),
        ])
        .output()
        .expect("run generate-delta");
    assert!(
        st4.status.success(),
        "generate-delta failed: {}",
        String::from_utf8_lossy(&st4.stderr)
    );

    let expected_v2_sha = sha256_hex(&app_v2);
    let st5 = Command::new(bin)
        .args([
            "apply-delta",
            "--old",
            v1_root.join("bin/main").to_str().unwrap(),
            "--patch",
            patch_file.to_str().unwrap(),
            "--out",
            restored_file.to_str().unwrap(),
            "--expected-sha256",
            &expected_v2_sha,
        ])
        .output()
        .expect("run apply-delta");
    assert!(
        st5.status.success(),
        "apply-delta failed: {}",
        String::from_utf8_lossy(&st5.stderr)
    );
    assert_eq!(fs::read(&restored_file).expect("read restored"), app_v2);

    let lib_patch = generate_delta(&app_v1, &app_v2).expect("lib delta");
    assert_eq!(fs::read(&patch_file).expect("read cli patch"), lib_patch);
    assert_eq!(apply_delta(&app_v1, &lib_patch).expect("lib apply"), app_v2);
}

#[test]
fn cli_decompress_roundtrips_pjlz_and_rejects_corrupted_inputs() {
    let tmp = TempDir::new("cli-decompress");
    let bin = env!("CARGO_BIN_EXE_unbound-updater");

    let help_top = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help_top.status.success());
    assert!(String::from_utf8_lossy(&help_top.stdout).contains("decompress"));

    let help_sub = Command::new(bin)
        .args(["decompress", "--help"])
        .output()
        .expect("run decompress --help");
    assert!(help_sub.status.success());
    assert!(
        String::from_utf8_lossy(&help_sub.stdout).contains("USAGE: unbound-updater decompress")
    );

    let mut payload = Vec::new();
    for i in 0u8..128 {
        payload.extend_from_slice(b"pengj-updater-cli-decompress-payload-");
        payload.push(i);
    }
    let compressed = compress_bytes(&payload);
    let in_file = tmp.path().join("asset.pjlz");
    fs::write(&in_file, &compressed).expect("write compressed input");

    let out_pos = tmp.path().join("nested/dir/restored-pos.bin");
    let st_pos = Command::new(bin)
        .args([
            "decompress",
            in_file.to_str().unwrap(),
            out_pos.to_str().unwrap(),
        ])
        .output()
        .expect("run decompress positional");
    assert!(
        st_pos.status.success(),
        "decompress positional failed: {}",
        String::from_utf8_lossy(&st_pos.stderr)
    );
    assert_eq!(fs::read(&out_pos).expect("read restored pos"), payload);

    let out_named = tmp.path().join("named/restored.bin");
    let expected_sha = sha256_hex(&payload);
    let st_named = Command::new(bin)
        .args([
            "decompress",
            "--in",
            in_file.to_str().unwrap(),
            "--out",
            out_named.to_str().unwrap(),
            "--expected-sha256",
            &expected_sha,
        ])
        .output()
        .expect("run decompress named");
    assert!(
        st_named.status.success(),
        "decompress named failed: {}",
        String::from_utf8_lossy(&st_named.stderr)
    );
    assert_eq!(fs::read(&out_named).expect("read restored named"), payload);

    let mut bad_magic = compressed.clone();
    bad_magic[0] ^= 0xFF;
    let bad_magic_file = tmp.path().join("bad-magic.pjlz");
    fs::write(&bad_magic_file, &bad_magic).expect("write bad magic");
    let bad_magic_out = tmp.path().join("should-not-exist-magic.bin");
    let st_bad_magic = Command::new(bin)
        .args([
            "decompress",
            bad_magic_file.to_str().unwrap(),
            bad_magic_out.to_str().unwrap(),
        ])
        .output()
        .expect("run decompress bad magic");
    assert!(!st_bad_magic.status.success());
    assert!(String::from_utf8_lossy(&st_bad_magic.stderr).contains("error:"));
    assert!(!bad_magic_out.exists());

    let trunc_file = tmp.path().join("truncated.pjlz");
    fs::write(&trunc_file, &compressed[..compressed.len() - 3]).expect("write truncated");
    let trunc_out = tmp.path().join("should-not-exist-trunc.bin");
    let st_trunc = Command::new(bin)
        .args([
            "decompress",
            trunc_file.to_str().unwrap(),
            trunc_out.to_str().unwrap(),
        ])
        .output()
        .expect("run decompress truncated");
    assert!(!st_trunc.status.success());
    assert!(String::from_utf8_lossy(&st_trunc.stderr).contains("error:"));
    assert!(!trunc_out.exists());

    let limit_out = tmp.path().join("should-not-exist-limit.bin");
    let st_limit = Command::new(bin)
        .args([
            "decompress",
            in_file.to_str().unwrap(),
            limit_out.to_str().unwrap(),
            "--max-bytes",
            "16",
        ])
        .output()
        .expect("run decompress max-bytes");
    assert!(!st_limit.status.success());
    assert!(!limit_out.exists());
}
