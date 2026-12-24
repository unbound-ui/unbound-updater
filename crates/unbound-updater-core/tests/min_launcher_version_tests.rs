use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use unbound_updater_core::external_updater::{
    ExternalUpdaterOptions, ExternalUpdaterRuntime, STAGED_MANIFEST_SCHEMA_VERSION,
    StagedReplacementEntry, StagedTransactionManifest, UNBOUND_INSTALLER_RECEIPT_FILENAME,
    run_with_runtime, sync_installer_receipt,
};
use unbound_updater_core::{
    PackManifestOptions, UpdateManifest, UpdateResult, pack_manifest, sha256_hex,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "unbound-updater-min-launcher-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct MockRuntime {
    arp_called: AtomicBool,
}

impl ExternalUpdaterRuntime for MockRuntime {
    fn is_process_alive(&self, _pid: u32) -> bool {
        false
    }

    fn sleep(&self, _duration: Duration) {}

    fn relaunch(&self, _exe: &Path, _working_dir: &Path) -> UpdateResult<Option<u32>> {
        Ok(None)
    }

    fn update_arp_display_version(
        &self,
        _app_id: &str,
        _per_machine: bool,
        _version: &str,
    ) -> Result<bool, String> {
        self.arp_called.store(true, Ordering::SeqCst);
        Ok(true)
    }
}

#[test]
fn pack_manifest_roundtrips_min_launcher_version_and_validates_semver() {
    let root = unique_temp_dir("manifest");
    let app_dir = root.join("app");
    let out_dir = root.join("out");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("game.bin"), b"payload-v1").unwrap();

    let opts = PackManifestOptions {
        root_dir: app_dir.clone(),
        version: String::from("0.2.0"),
        channel: String::from("stable"),
        platform: String::from("windows-x64"),
        asset_base_url: String::from("https://example.invalid/releases/v0.2.0"),
        min_launcher_version: Some(String::from("0.7.0")),
        out_dir: out_dir.clone(),
        out_manifest: out_dir.join("update-manifest.json"),
        ..PackManifestOptions::default()
    };

    let report = pack_manifest(&opts).expect("pack_manifest with min_launcher_version");
    assert_eq!(
        report.manifest.min_launcher_version.as_deref(),
        Some("0.7.0")
    );

    let json = fs::read_to_string(&report.manifest_path).unwrap();
    assert!(json.contains("\"min_launcher_version\": \"0.7.0\""));
    let parsed = UpdateManifest::from_json(&json).expect("parse roundtrip");
    assert_eq!(parsed.min_launcher_version.as_deref(), Some("0.7.0"));

    // canonical_signing_bytes must cover min_launcher_version
    let mut altered = parsed.clone();
    altered.min_launcher_version = Some(String::from("0.8.0"));
    assert_ne!(
        parsed.canonical_signing_bytes(),
        altered.canonical_signing_bytes()
    );

    // Invalid SemVer must be rejected
    let invalid_json = json.replace("\"0.7.0\"", "\"not-a-semver\"");
    assert!(UpdateManifest::from_json(&invalid_json).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn external_updater_skip_installer_version_sync_preserves_game_version_and_arp() {
    let root = unique_temp_dir("skip-sync");
    let target_dir = root.join("install");
    let stage_dir = root.join("stage");
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&stage_dir).unwrap();

    let launcher_path = target_dir.join("unbound-launcher.exe");
    fs::write(&launcher_path, b"old-launcher").unwrap();

    let receipt_path = target_dir.join(UNBOUND_INSTALLER_RECEIPT_FILENAME);
    let receipt_json = r#"{
  "schema_version": 2,
  "app_id": "unbound-engine-survivor-demo",
  "version": "0.1.0",
  "scope": "per_user",
  "arp_registered": true,
  "installed_files": []
}"#;
    fs::write(&receipt_path, receipt_json).unwrap();

    let staged_launcher = stage_dir.join("unbound-launcher.exe");
    let new_bytes = b"new-launcher-v0.8.0";
    fs::write(&staged_launcher, new_bytes).unwrap();

    let staged_manifest = StagedTransactionManifest {
        schema_version: STAGED_MANIFEST_SCHEMA_VERSION,
        target_version: String::from("0.8.0"),
        entries: vec![StagedReplacementEntry {
            relative_path: String::from("unbound-launcher.exe"),
            staged_path: staged_launcher,
            sha256: sha256_hex(new_bytes),
            executable: true,
        }],
        removed_files: Vec::new(),
    };
    let manifest_path = stage_dir.join("manifest.json");
    fs::write(&manifest_path, staged_manifest.to_json_string()).unwrap();

    let args = vec![
        String::from("--manifest"),
        manifest_path.to_string_lossy().into_owned(),
        String::from("--target-dir"),
        target_dir.to_string_lossy().into_owned(),
        String::from("--skip-installer-version-sync"),
        String::from("--no-relaunch"),
    ];
    let runtime = MockRuntime {
        arp_called: AtomicBool::new(false),
    };
    let report = run_with_runtime(&args, &ExternalUpdaterOptions::default(), &runtime)
        .expect("external updater run");

    assert!(report.installer_receipt_synced);
    assert!(!report.arp_version_synced);
    assert!(!runtime.arp_called.load(Ordering::SeqCst));
    assert_eq!(fs::read(&launcher_path).unwrap(), new_bytes);

    let updated_receipt = fs::read_to_string(&receipt_path).unwrap();
    assert!(
        updated_receipt.contains("\"version\": \"0.1.0\""),
        "expected game version 0.1.0 to remain unchanged, got:\n{updated_receipt}"
    );
    assert!(updated_receipt.contains("unbound-launcher.exe"));

    // Public helper with Some("0.2.0") updates receipt version
    let game_file = target_dir.join("game").join("survivor-demo.exe");
    let (synced, _) = sync_installer_receipt(&target_dir, Some("0.2.0"), &[game_file], &[]);
    assert!(synced);
    let game_updated_receipt = fs::read_to_string(&receipt_path).unwrap();
    assert!(game_updated_receipt.contains("\"version\": \"0.2.0\""));
    assert!(game_updated_receipt.contains("survivor-demo.exe"));

    let _ = fs::remove_dir_all(&root);
}
