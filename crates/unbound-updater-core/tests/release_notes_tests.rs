//! 验证 `UpdateManifest.release_notes` 与 GitHub Release `body` 解析的端到端行为。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use unbound_updater_core::manifest::{
    MAX_RELEASE_NOTES_BYTES, PackManifestOptions, UpdateManifest, pack_manifest,
};
use unbound_updater_core::source::parse_github_releases_json;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "unbound-updater-release-notes-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn pack_manifest_roundtrips_release_notes_and_covers_signing_bytes() {
    let base = temp_dir("roundtrip");
    let root = base.join("root");
    let out = base.join("out");
    fs::create_dir_all(&root).expect("create root");
    fs::write(root.join("app.bin"), b"hello-world").expect("write payload");

    let opts = PackManifestOptions {
        root_dir: root,
        version: String::from("1.2.3"),
        platform: String::from("windows-x64"),
        asset_base_url: String::from("https://example.invalid/releases/v1.2.3"),
        release_notes: Some(String::from("- Added new boss\n- Fixed crash on launch")),
        out_dir: out.clone(),
        out_manifest: out.join("update-manifest.json"),
        ..PackManifestOptions::default()
    };

    let report = pack_manifest(&opts).expect("pack_manifest with release_notes");
    assert_eq!(
        report.manifest.release_notes.as_deref(),
        Some("- Added new boss\n- Fixed crash on launch")
    );

    let json = fs::read_to_string(&report.manifest_path).expect("read manifest json");
    assert!(json.contains("\"release_notes\":"));

    let parsed = UpdateManifest::from_json(&json).expect("parse manifest json");
    assert_eq!(
        parsed.release_notes.as_deref(),
        Some("- Added new boss\n- Fixed crash on launch")
    );

    let mut altered = parsed.clone();
    altered.release_notes = Some(String::from("- Tampered notes"));
    assert_ne!(
        parsed.canonical_signing_bytes(),
        altered.canonical_signing_bytes()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn manifest_rejects_oversized_release_notes_and_ignores_blank_notes() {
    let base = temp_dir("limits");
    let root = base.join("root");
    let out = base.join("out");
    fs::create_dir_all(&root).expect("create root");
    fs::write(root.join("app.bin"), b"payload").expect("write payload");

    let blank_opts = PackManifestOptions {
        root_dir: root.clone(),
        version: String::from("1.0.0"),
        platform: String::from("linux-x64"),
        asset_base_url: String::from("https://example.invalid/releases/v1.0.0"),
        release_notes: Some(String::from("   \n\t  ")),
        out_dir: out.clone(),
        out_manifest: out.join("blank.json"),
        ..PackManifestOptions::default()
    };
    let report = pack_manifest(&blank_opts).expect("blank notes should normalize to None");
    assert_eq!(report.manifest.release_notes, None);

    let oversized = "x".repeat(MAX_RELEASE_NOTES_BYTES + 1);
    let mut bad = report.manifest.clone();
    bad.release_notes = Some(oversized);
    assert!(bad.validate().is_err());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn github_releases_parser_extracts_body_into_release_notes() {
    let payload = r###"[
        {
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "body": "## Highlights\n- Improved frame pacing",
            "assets": []
        },
        {
            "tag_name": "v0.1.0",
            "draft": false,
            "prerelease": false,
            "body": "   ",
            "assets": []
        }
    ]"###;

    let releases = parse_github_releases_json("unbound-ui/unbound-engine", payload)
        .expect("parse github releases");
    assert_eq!(releases.len(), 2);
    assert_eq!(
        releases[0].release_notes.as_deref(),
        Some("## Highlights\n- Improved frame pacing")
    );
    assert_eq!(releases[1].release_notes, None);
}
