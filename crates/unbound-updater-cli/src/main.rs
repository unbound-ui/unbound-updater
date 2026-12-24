//! `unbound-updater` 轻量离线打包、校验与二进制差分 CLI 工具。
//!
//! 供 CI 发布流水线与本地打包工具直接调用，提供：
//! - `pack-manifest`：扫描应用目录并结合历史清单/基线产出 `update-manifest.json`、单文件资产与差分补丁；
//! - `verify-manifest`：校验清单结构、安全相对路径、本地资产哈希完整性与可选增量演练计划；
//! - `generate-delta`：独立生成 `pengj-delta-v1` 二进制差分补丁；
//! - `apply-delta`：独立应用 `pengj-delta-v1` 二进制差分补丁并可选核验目标 SHA-256；
//! - `decompress`：使用原生 Rust `PJLZ1` 解码器高速解压 `.pjlz` 归档文件。

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use unbound_updater_core::{
    ChecksumVerifier, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_PATCH_THRESHOLD, FullPackage,
    PackManifestOptions, UpdateError, UpdateManifest, UpdateResult, apply_delta, decompress_bytes,
    generate_delta, generate_delta_with_threshold, pack_manifest, plan_update, sha256_hex,
    verify_manifest_assets,
};

const USAGE: &str = "\
unbound-updater - Delta update manifest packer, verifier, and binary diff CLI

USAGE:
    unbound-updater <COMMAND> [OPTIONS]

COMMANDS:
    pack-manifest    Scan an app root and emit update-manifest.json, file assets, and deltas
    verify-manifest  Validate manifest schema, paths, optional local assets, and optional update plan
    generate-delta   Generate a pengj-delta-v1 binary patch between two files
    apply-delta      Apply a pengj-delta-v1 binary patch to reconstruct the target file
    decompress       Decompress a PJLZ1 (.pjlz) archive file using the native Rust decoder

OPTIONS:
    -h, --help       Print help information
    -V, --version    Print version information
";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> UpdateResult<()> {
    let Some(first) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return Err(UpdateError::InvalidManifest(String::from(
            "missing subcommand (run with --help)",
        )));
    };

    match first {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" => {
            println!("unbound-updater {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "pack-manifest" => cmd_pack_manifest(&args[1..]),
        "verify-manifest" => cmd_verify_manifest(&args[1..]),
        "generate-delta" => cmd_generate_delta(&args[1..]),
        "apply-delta" => cmd_apply_delta(&args[1..]),
        "decompress" => cmd_decompress(&args[1..]),
        other => Err(UpdateError::InvalidManifest(format!(
            "unknown subcommand `{other}` (run with --help)"
        ))),
    }
}

fn cmd_pack_manifest(args: &[String]) -> UpdateResult<()> {
    let mut opts = PackManifestOptions::default();
    let mut out_manifest_explicit: Option<PathBuf> = None;
    let mut full_url: Option<String> = None;
    let mut full_sha256: Option<String> = None;
    let mut full_size: Option<u64> = None;
    let mut full_compression: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-h" | "--help" => {
                println!(
                    "USAGE: unbound-updater pack-manifest --root <DIR> --version <VER> --platform <PLAT> --asset-base-url <URL> --out-dir <DIR> [OPTIONS]"
                );
                return Ok(());
            }
            "--root" => {
                opts.root_dir = PathBuf::from(next_value(args, &mut i, flag)?);
            }
            "--version" => {
                opts.version = next_value(args, &mut i, flag)?;
            }
            "--channel" => {
                opts.channel = next_value(args, &mut i, flag)?;
            }
            "--platform" => {
                opts.platform = next_value(args, &mut i, flag)?;
            }
            "--asset-base-url" => {
                opts.asset_base_url = next_value(args, &mut i, flag)?;
            }
            "--published-at" => {
                opts.published_at = Some(next_value(args, &mut i, flag)?);
            }
            "--immutable-components" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.immutable_components.extend(split_csv(&raw));
            }
            "--delta-targets" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.delta_targets.extend(split_csv(&raw));
            }
            "--prev-manifest" => {
                opts.prev_manifests
                    .push(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--prev-dir" => {
                opts.prev_dirs
                    .push(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--patch-threshold" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.patch_threshold = raw.parse::<f64>().map_err(|_| {
                    UpdateError::InvalidManifest(format!("invalid --patch-threshold `{raw}`"))
                })?;
            }
            "--compression" => {
                opts.compression = next_value(args, &mut i, flag)?;
            }
            "--out-dir" => {
                opts.out_dir = PathBuf::from(next_value(args, &mut i, flag)?);
            }
            "--out-manifest" => {
                out_manifest_explicit = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--full-package-url" => {
                full_url = Some(next_value(args, &mut i, flag)?);
            }
            "--full-package-sha256" => {
                full_sha256 = Some(next_value(args, &mut i, flag)?);
            }
            "--full-package-size" => {
                let raw = next_value(args, &mut i, flag)?;
                full_size = Some(raw.parse::<u64>().map_err(|_| {
                    UpdateError::InvalidManifest(format!("invalid --full-package-size `{raw}`"))
                })?);
            }
            "--full-package-compression" => {
                full_compression = Some(next_value(args, &mut i, flag)?);
            }
            "--min-launcher-version" => {
                opts.min_launcher_version = Some(next_value(args, &mut i, flag)?);
            }
            other => {
                return Err(UpdateError::InvalidManifest(format!(
                    "unknown option `{other}` for pack-manifest"
                )));
            }
        }
        i += 1;
    }

    if opts.root_dir.as_os_str().is_empty()
        || opts.version.is_empty()
        || opts.platform.is_empty()
        || opts.asset_base_url.is_empty()
        || opts.out_dir.as_os_str().is_empty()
    {
        return Err(UpdateError::InvalidManifest(String::from(
            "pack-manifest requires --root, --version, --platform, --asset-base-url, and --out-dir",
        )));
    }

    if let Some(url) = full_url {
        let sha256 = full_sha256.ok_or_else(|| {
            UpdateError::InvalidManifest(String::from(
                "--full-package-sha256 is required when --full-package-url is set",
            ))
        })?;
        let size = full_size.ok_or_else(|| {
            UpdateError::InvalidManifest(String::from(
                "--full-package-size is required when --full-package-url is set",
            ))
        })?;
        opts.full_package = Some(FullPackage {
            url,
            sha256,
            size,
            compression: full_compression.unwrap_or_else(|| String::from("tar.gz")),
        });
    }

    opts.out_manifest =
        out_manifest_explicit.unwrap_or_else(|| opts.out_dir.join("update-manifest.json"));

    let report = pack_manifest(&opts)?;
    println!(
        "packed manifest={} version={} files={} reused={} emitted={} deltas={} omitted_deltas={} removed={}",
        report.manifest_path.display(),
        report.manifest.version,
        report.manifest.files.len(),
        report.reused_files,
        report.emitted_files,
        report.emitted_deltas,
        report.omitted_deltas,
        report.removed_files
    );
    Ok(())
}

fn cmd_verify_manifest(args: &[String]) -> UpdateResult<()> {
    let mut manifest_path: Option<PathBuf> = None;
    let mut assets_dir: Option<PathBuf> = None;
    let mut app_dir: Option<PathBuf> = None;
    let mut current_version: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-h" | "--help" => {
                println!(
                    "USAGE: unbound-updater verify-manifest --manifest <PATH> [--assets-dir <DIR>] [--app-dir <DIR>] [--current-version <VER>]"
                );
                return Ok(());
            }
            "--manifest" => {
                manifest_path = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--assets-dir" => {
                assets_dir = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--app-dir" => {
                app_dir = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--current-version" => {
                current_version = Some(next_value(args, &mut i, flag)?);
            }
            other => {
                return Err(UpdateError::InvalidManifest(format!(
                    "unknown option `{other}` for verify-manifest"
                )));
            }
        }
        i += 1;
    }

    let path = manifest_path.ok_or_else(|| {
        UpdateError::InvalidManifest(String::from("verify-manifest requires --manifest <PATH>"))
    })?;
    let raw = fs::read_to_string(&path)?;
    let manifest = UpdateManifest::from_json(&raw)?;

    let verified_assets = match &assets_dir {
        Some(dir) => verify_manifest_assets(&manifest, dir)?,
        None => 0,
    };

    println!(
        "verified manifest={} version={} channel={} platform={} files={} deltas={} removed={} assets_checked={}",
        path.display(),
        manifest.version,
        manifest.channel,
        manifest.platform,
        manifest.files.len(),
        manifest.deltas.len(),
        manifest.removed_files.len(),
        verified_assets
    );

    if let Some(dir) = &app_dir {
        let plan = plan_update(dir, &manifest, current_version.as_deref())?;
        println!(
            "plan skip={} delta={} full={} remove={} download_bytes={} saved_bytes={} savings_pct={:.1}",
            plan.summary.skip_count,
            plan.summary.delta_count,
            plan.summary.download_full_count,
            plan.summary.remove_count,
            plan.summary.download_bytes,
            plan.summary.saved_bytes,
            plan.summary.savings_ratio * 100.0
        );
    }

    Ok(())
}

fn cmd_generate_delta(args: &[String]) -> UpdateResult<()> {
    let mut old_path: Option<PathBuf> = None;
    let mut new_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut threshold: Option<f64> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-h" | "--help" => {
                println!(
                    "USAGE: unbound-updater generate-delta --old <PATH> --new <PATH> --out <PATH> [--threshold <0..=1>]"
                );
                return Ok(());
            }
            "--old" => old_path = Some(PathBuf::from(next_value(args, &mut i, flag)?)),
            "--new" => new_path = Some(PathBuf::from(next_value(args, &mut i, flag)?)),
            "--out" => out_path = Some(PathBuf::from(next_value(args, &mut i, flag)?)),
            "--threshold" => {
                let raw = next_value(args, &mut i, flag)?;
                threshold = Some(
                    raw.parse::<f64>()
                        .map_err(|_| UpdateError::Delta(format!("invalid --threshold `{raw}`")))?,
                );
            }
            other => {
                return Err(UpdateError::Delta(format!(
                    "unknown option `{other}` for generate-delta"
                )));
            }
        }
        i += 1;
    }

    let old_file = old_path
        .ok_or_else(|| UpdateError::Delta(String::from("generate-delta requires --old <PATH>")))?;
    let new_file = new_path
        .ok_or_else(|| UpdateError::Delta(String::from("generate-delta requires --new <PATH>")))?;
    let out_file = out_path
        .ok_or_else(|| UpdateError::Delta(String::from("generate-delta requires --out <PATH>")))?;

    let old_bytes = fs::read(&old_file)?;
    let new_bytes = fs::read(&new_file)?;

    let patch = match threshold {
        Some(limit) => {
            let Some(p) = generate_delta_with_threshold(
                &old_bytes,
                &new_bytes,
                new_bytes.len() as u64,
                limit,
            )?
            else {
                return Err(UpdateError::Delta(format!(
                    "delta patch exceeded threshold {limit:.2} (default={DEFAULT_PATCH_THRESHOLD:.2})"
                )));
            };
            p
        }
        None => generate_delta(&old_bytes, &new_bytes)?,
    };

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&out_file, &patch)?;
    println!(
        "generated delta={} old_bytes={} new_bytes={} patch_bytes={} sha256={}",
        out_file.display(),
        old_bytes.len(),
        new_bytes.len(),
        patch.len(),
        sha256_hex(&patch)
    );
    Ok(())
}

fn cmd_apply_delta(args: &[String]) -> UpdateResult<()> {
    let mut old_path: Option<PathBuf> = None;
    let mut patch_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut expected_sha256: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-h" | "--help" => {
                println!(
                    "USAGE: unbound-updater apply-delta --old <PATH> --patch <PATH> --out <PATH> [--expected-sha256 <HEX>]"
                );
                return Ok(());
            }
            "--old" => old_path = Some(PathBuf::from(next_value(args, &mut i, flag)?)),
            "--patch" => patch_path = Some(PathBuf::from(next_value(args, &mut i, flag)?)),
            "--out" => out_path = Some(PathBuf::from(next_value(args, &mut i, flag)?)),
            "--expected-sha256" => expected_sha256 = Some(next_value(args, &mut i, flag)?),
            other => {
                return Err(UpdateError::Delta(format!(
                    "unknown option `{other}` for apply-delta"
                )));
            }
        }
        i += 1;
    }

    let old_file = old_path
        .ok_or_else(|| UpdateError::Delta(String::from("apply-delta requires --old <PATH>")))?;
    let patch_file = patch_path
        .ok_or_else(|| UpdateError::Delta(String::from("apply-delta requires --patch <PATH>")))?;
    let out_file = out_path
        .ok_or_else(|| UpdateError::Delta(String::from("apply-delta requires --out <PATH>")))?;

    let old_bytes = fs::read(&old_file)?;
    let patch_bytes = fs::read(&patch_file)?;
    let restored = apply_delta(&old_bytes, &patch_bytes)?;
    let digest = if let Some(expected) = &expected_sha256 {
        ChecksumVerifier::verify_bytes(&out_file.display().to_string(), &restored, expected)?
    } else {
        sha256_hex(&restored)
    };

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&out_file, &restored)?;
    println!(
        "applied delta={} output={} bytes={} sha256={digest}",
        patch_file.display(),
        out_file.display(),
        restored.len()
    );
    Ok(())
}

fn cmd_decompress(args: &[String]) -> UpdateResult<()> {
    let mut in_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut expected_sha256: Option<String> = None;
    let mut max_bytes: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                println!(
                    "USAGE: unbound-updater decompress <INPUT> <OUTPUT> [--expected-sha256 <HEX>] [--max-bytes <BYTES>]\n       unbound-updater decompress --in <PATH> --out <PATH> [--expected-sha256 <HEX>] [--max-bytes <BYTES>]"
                );
                return Ok(());
            }
            "--in" | "--input" => {
                if in_path.is_some() {
                    return Err(UpdateError::Delta(String::from(
                        "duplicate input path for decompress",
                    )));
                }
                in_path = Some(PathBuf::from(next_value(args, &mut i, arg)?));
            }
            "--out" | "--output" => {
                if out_path.is_some() {
                    return Err(UpdateError::Delta(String::from(
                        "duplicate output path for decompress",
                    )));
                }
                out_path = Some(PathBuf::from(next_value(args, &mut i, arg)?));
            }
            "--expected-sha256" => {
                expected_sha256 = Some(next_value(args, &mut i, arg)?);
            }
            "--max-bytes" => {
                let raw = next_value(args, &mut i, arg)?;
                max_bytes = Some(
                    raw.parse::<usize>()
                        .map_err(|_| UpdateError::Delta(format!("invalid --max-bytes `{raw}`")))?,
                );
            }
            other if other.starts_with('-') => {
                return Err(UpdateError::Delta(format!(
                    "unknown option `{other}` for decompress"
                )));
            }
            positional => {
                if in_path.is_none() {
                    in_path = Some(PathBuf::from(positional));
                } else if out_path.is_none() {
                    out_path = Some(PathBuf::from(positional));
                } else {
                    return Err(UpdateError::Delta(format!(
                        "unexpected positional argument `{positional}` for decompress"
                    )));
                }
            }
        }
        i += 1;
    }

    let in_file = in_path.ok_or_else(|| {
        UpdateError::Delta(String::from(
            "decompress requires <INPUT> <OUTPUT> (or --in <PATH> --out <PATH>)",
        ))
    })?;
    let out_file = out_path.ok_or_else(|| {
        UpdateError::Delta(String::from(
            "decompress requires <INPUT> <OUTPUT> (or --in <PATH> --out <PATH>)",
        ))
    })?;

    let compressed = fs::read(&in_file)?;
    let limit = max_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
    let restored = decompress_bytes(&compressed, limit)?;
    let verified_sha256 = if let Some(expected) = &expected_sha256 {
        Some(ChecksumVerifier::verify_bytes(
            &out_file.display().to_string(),
            &restored,
            expected,
        )?)
    } else {
        None
    };

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&out_file, &restored)?;

    if let Some(digest) = verified_sha256 {
        println!(
            "decompressed input={} output={} in_bytes={} out_bytes={} sha256={digest}",
            in_file.display(),
            out_file.display(),
            compressed.len(),
            restored.len()
        );
    } else {
        println!(
            "decompressed input={} output={} in_bytes={} out_bytes={}",
            in_file.display(),
            out_file.display(),
            compressed.len(),
            restored.len()
        );
    }
    Ok(())
}

fn next_value(args: &[String], index: &mut usize, flag: &str) -> UpdateResult<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| UpdateError::InvalidManifest(format!("option `{flag}` requires a value")))
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}
