//! `unbound-updater` 轻量离线打包、校验与二进制差分 CLI 工具。
//!
//! 供 CI 发布流水线与本地打包工具直接调用，提供：
//! - `pack-manifest`：扫描应用目录并结合历史清单/基线产出 `update-manifest.json`、单文件资产与差分补丁；
//! - `verify-manifest`：校验清单结构、安全相对路径、本地资产哈希完整性与可选增量演练计划；
//! - `generate-delta`：独立生成 `pengj-delta-v1` 二进制差分补丁；
//! - `apply-delta`：独立应用 `pengj-delta-v1` 二进制差分补丁并可选核验目标 SHA-256；
//! - `decompress`：使用原生 Rust `PJLZ1` 解码器高速解压 `.pjlz` 归档文件。

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use unbound_updater_core::{
    ChecksumVerifier, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_PATCH_THRESHOLD, FullPackage,
    PackManifestOptions, UpdateError, UpdateManifest, UpdateResult, apply_delta, decompress_bytes,
    generate_delta, generate_delta_with_threshold, pack_manifest, plan_update, sha256_hex,
    verify_manifest_assets,
};

/// 单次 CLI 调用允许的最大参数个数，防止异常超长参数列表导致内存消耗。
const MAX_CLI_ARGS: usize = 512;

/// 单个 CLI 参数或路径允许的最大字节长度。
const MAX_ARG_LEN: usize = 4096;

/// 列表型参数（如 `--prev-manifest`、`--prev-dir`、CSV 项）允许的最大元素数量。
const MAX_LIST_ITEMS: usize = 256;

/// JSON 清单文件有界读取上限（16 MiB），防止异常大文件导致 OOM。
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// 二进制差分 / 压缩输入文件有界读取上限（与 core 默认输出上限 512 MiB 对齐）。
const MAX_BINARY_INPUT_BYTES: u64 = DEFAULT_MAX_OUTPUT_BYTES as u64;

/// `decompress --max-bytes` 允许设置的最大输出上限（1 GiB）。
const MAX_DECOMPRESS_OUTPUT_BYTES: usize = DEFAULT_MAX_OUTPUT_BYTES.saturating_mul(2);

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
    validate_cli_args(args)?;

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
                let raw = next_value(args, &mut i, flag)?;
                opts.root_dir = validate_cli_path(raw, flag, false)?;
            }
            "--version" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.version = validate_non_empty_value(raw, flag)?.to_owned();
            }
            "--channel" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.channel = validate_non_empty_value(raw, flag)?.to_owned();
            }
            "--platform" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.platform = validate_non_empty_value(raw, flag)?.to_owned();
            }
            "--asset-base-url" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.asset_base_url = validate_non_empty_value(raw, flag)?.to_owned();
            }
            "--published-at" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.published_at = Some(validate_non_empty_value(raw, flag)?.to_owned());
            }
            "--immutable-components" => {
                let raw = next_value(args, &mut i, flag)?;
                push_csv_into(raw, &mut opts.immutable_components, flag)?;
            }
            "--delta-targets" => {
                let raw = next_value(args, &mut i, flag)?;
                push_csv_into(raw, &mut opts.delta_targets, flag)?;
            }
            "--prev-manifest" => {
                let raw = next_value(args, &mut i, flag)?;
                let path = validate_cli_path(raw, flag, false)?;
                push_unique_path(&mut opts.prev_manifests, path, flag)?;
            }
            "--prev-dir" => {
                let raw = next_value(args, &mut i, flag)?;
                let path = validate_cli_path(raw, flag, false)?;
                push_unique_path(&mut opts.prev_dirs, path, flag)?;
            }
            "--patch-threshold" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.patch_threshold = parse_unit_ratio(raw, flag, false)?;
            }
            "--compression" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.compression = validate_non_empty_value(raw, flag)?.to_owned();
            }
            "--out-dir" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.out_dir = validate_cli_path(raw, flag, false)?;
            }
            "--out-manifest" => {
                let raw = next_value(args, &mut i, flag)?;
                out_manifest_explicit = Some(validate_cli_path(raw, flag, false)?);
            }
            "--full-package-url" => {
                let raw = next_value(args, &mut i, flag)?;
                full_url = Some(validate_non_empty_value(raw, flag)?.to_owned());
            }
            "--full-package-sha256" => {
                let raw = next_value(args, &mut i, flag)?;
                full_sha256 = Some(validate_sha256_hex(raw, flag, false)?.to_owned());
            }
            "--full-package-size" => {
                let raw = next_value(args, &mut i, flag)?;
                full_size = Some(raw.parse::<u64>().map_err(|_| {
                    UpdateError::InvalidManifest(format!("invalid --full-package-size `{raw}`"))
                })?);
            }
            "--full-package-compression" => {
                let raw = next_value(args, &mut i, flag)?;
                full_compression = Some(validate_non_empty_value(raw, flag)?.to_owned());
            }
            "--min-launcher-version" => {
                let raw = next_value(args, &mut i, flag)?;
                opts.min_launcher_version = Some(validate_non_empty_value(raw, flag)?.to_owned());
            }
            "--release-notes" => {
                let raw = next_value(args, &mut i, flag)?;
                let trimmed = raw.trim();
                opts.release_notes = if trimmed.is_empty() {
                    None
                } else {
                    Some(raw.to_owned())
                };
            }
            "--release-notes-file" => {
                let raw = next_value(args, &mut i, flag)?;
                let path = PathBuf::from(validate_non_empty_value(raw, flag)?);
                let bytes = read_bounded_bytes(
                    &path,
                    unbound_updater_core::manifest::MAX_RELEASE_NOTES_BYTES as u64,
                    flag,
                    false,
                )?;
                let content = String::from_utf8(bytes).map_err(|err| {
                    UpdateError::InvalidManifest(format!(
                        "--release-notes-file `{}` is not valid UTF-8: {err}",
                        path.display()
                    ))
                })?;
                opts.release_notes = if content.trim().is_empty() {
                    None
                } else {
                    Some(content)
                };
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

    validate_input_dir_path(&opts.root_dir, "--root", false)?;
    validate_output_dir_path(&opts.out_dir, "--out-dir", false)?;
    for prev_manifest in &opts.prev_manifests {
        validate_input_file_size(prev_manifest, MAX_MANIFEST_BYTES, "--prev-manifest", false)?;
    }
    for prev_dir in &opts.prev_dirs {
        validate_input_dir_path(prev_dir, "--prev-dir", false)?;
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
    validate_output_file_path(&opts.out_manifest, "--out-manifest", false)?;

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
    let mut current_version: Option<&str> = None;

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
                let raw = next_value(args, &mut i, flag)?;
                manifest_path = Some(validate_cli_path(raw, flag, false)?);
            }
            "--assets-dir" => {
                let raw = next_value(args, &mut i, flag)?;
                assets_dir = Some(validate_cli_path(raw, flag, false)?);
            }
            "--app-dir" => {
                let raw = next_value(args, &mut i, flag)?;
                app_dir = Some(validate_cli_path(raw, flag, false)?);
            }
            "--current-version" => {
                let raw = next_value(args, &mut i, flag)?;
                current_version = Some(validate_non_empty_value(raw, flag)?);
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
    if let Some(dir) = &assets_dir {
        validate_input_dir_path(dir, "--assets-dir", false)?;
    }
    if let Some(dir) = &app_dir {
        validate_input_dir_path(dir, "--app-dir", false)?;
    }

    let raw = read_bounded_string(&path, MAX_MANIFEST_BYTES, "--manifest")?;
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
        let plan = plan_update(dir, &manifest, current_version)?;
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
            "--old" => {
                let raw = next_value(args, &mut i, flag)?;
                old_path = Some(validate_cli_path(raw, flag, true)?);
            }
            "--new" => {
                let raw = next_value(args, &mut i, flag)?;
                new_path = Some(validate_cli_path(raw, flag, true)?);
            }
            "--out" => {
                let raw = next_value(args, &mut i, flag)?;
                out_path = Some(validate_cli_path(raw, flag, true)?);
            }
            "--threshold" => {
                let raw = next_value(args, &mut i, flag)?;
                threshold = Some(parse_unit_ratio(raw, flag, true)?);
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

    validate_output_file_path(&out_file, "--out", true)?;
    let old_bytes = read_bounded_bytes(&old_file, MAX_BINARY_INPUT_BYTES, "--old", true)?;
    let new_bytes_owned;
    let new_bytes: &[u8] = if new_file == old_file {
        &old_bytes
    } else {
        new_bytes_owned = read_bounded_bytes(&new_file, MAX_BINARY_INPUT_BYTES, "--new", true)?;
        &new_bytes_owned
    };

    let patch = match threshold {
        Some(limit) => {
            let Some(p) = generate_delta_with_threshold(
                &old_bytes,
                new_bytes,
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
        None => generate_delta(&old_bytes, new_bytes)?,
    };

    write_output_file(&out_file, &patch)?;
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
    let mut expected_sha256: Option<&str> = None;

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
            "--old" => {
                let raw = next_value(args, &mut i, flag)?;
                old_path = Some(validate_cli_path(raw, flag, true)?);
            }
            "--patch" => {
                let raw = next_value(args, &mut i, flag)?;
                patch_path = Some(validate_cli_path(raw, flag, true)?);
            }
            "--out" => {
                let raw = next_value(args, &mut i, flag)?;
                out_path = Some(validate_cli_path(raw, flag, true)?);
            }
            "--expected-sha256" => {
                let raw = next_value(args, &mut i, flag)?;
                expected_sha256 = Some(validate_sha256_hex(raw, flag, true)?);
            }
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

    validate_output_file_path(&out_file, "--out", true)?;
    let old_bytes = read_bounded_bytes(&old_file, MAX_BINARY_INPUT_BYTES, "--old", true)?;
    let patch_bytes = read_bounded_bytes(&patch_file, MAX_BINARY_INPUT_BYTES, "--patch", true)?;
    let restored = apply_delta(&old_bytes, &patch_bytes)?;
    let digest = if let Some(expected) = expected_sha256 {
        let out_label = out_file.to_string_lossy();
        ChecksumVerifier::verify_bytes(&out_label, &restored, expected)?
    } else {
        sha256_hex(&restored)
    };

    write_output_file(&out_file, &restored)?;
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
    let mut expected_sha256: Option<&str> = None;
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
                let raw = next_value(args, &mut i, arg)?;
                in_path = Some(validate_cli_path(raw, arg, true)?);
            }
            "--out" | "--output" => {
                if out_path.is_some() {
                    return Err(UpdateError::Delta(String::from(
                        "duplicate output path for decompress",
                    )));
                }
                let raw = next_value(args, &mut i, arg)?;
                out_path = Some(validate_cli_path(raw, arg, true)?);
            }
            "--expected-sha256" => {
                let raw = next_value(args, &mut i, arg)?;
                expected_sha256 = Some(validate_sha256_hex(raw, arg, true)?);
            }
            "--max-bytes" => {
                let raw = next_value(args, &mut i, arg)?;
                let parsed = raw
                    .parse::<usize>()
                    .map_err(|_| UpdateError::Delta(format!("invalid --max-bytes `{raw}`")))?;
                if parsed > MAX_DECOMPRESS_OUTPUT_BYTES {
                    return Err(UpdateError::Delta(format!(
                        "--max-bytes exceeds safety limit of {MAX_DECOMPRESS_OUTPUT_BYTES} bytes"
                    )));
                }
                max_bytes = Some(parsed);
            }
            other if other.starts_with('-') => {
                return Err(UpdateError::Delta(format!(
                    "unknown option `{other}` for decompress"
                )));
            }
            positional => {
                if in_path.is_none() {
                    in_path = Some(validate_cli_path(positional, "<INPUT>", true)?);
                } else if out_path.is_none() {
                    out_path = Some(validate_cli_path(positional, "<OUTPUT>", true)?);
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

    validate_output_file_path(&out_file, "--out", true)?;
    let compressed = read_bounded_bytes(&in_file, MAX_BINARY_INPUT_BYTES, "--in", true)?;
    let limit = max_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
    let restored = decompress_bytes(&compressed, limit)?;
    let verified_sha256 = if let Some(expected) = expected_sha256 {
        let out_label = out_file.to_string_lossy();
        Some(ChecksumVerifier::verify_bytes(
            &out_label, &restored, expected,
        )?)
    } else {
        None
    };

    write_output_file(&out_file, &restored)?;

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

fn validate_cli_args(args: &[String]) -> UpdateResult<()> {
    if args.len() > MAX_CLI_ARGS {
        return Err(UpdateError::InvalidManifest(format!(
            "too many CLI arguments: {} (max {MAX_CLI_ARGS})",
            args.len()
        )));
    }
    for arg in args {
        if arg.len() > MAX_ARG_LEN {
            return Err(UpdateError::InvalidManifest(format!(
                "CLI argument exceeds maximum length of {MAX_ARG_LEN} bytes"
            )));
        }
        if arg.contains('\0') {
            return Err(UpdateError::InvalidManifest(String::from(
                "CLI argument must not contain NUL bytes",
            )));
        }
    }
    Ok(())
}

fn next_value<'a>(args: &'a [String], index: &mut usize, flag: &str) -> UpdateResult<&'a str> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("option `{flag}` requires a value")))
}

fn validate_non_empty_value<'a>(raw: &'a str, flag: &str) -> UpdateResult<&'a str> {
    if raw.len() > MAX_ARG_LEN {
        return Err(UpdateError::InvalidManifest(format!(
            "option `{flag}` value exceeds maximum length of {MAX_ARG_LEN} bytes"
        )));
    }
    if raw.contains('\0') {
        return Err(UpdateError::InvalidManifest(format!(
            "option `{flag}` value must not contain NUL bytes"
        )));
    }
    if raw.trim().is_empty() {
        return Err(UpdateError::InvalidManifest(format!(
            "option `{flag}` requires a non-empty value"
        )));
    }
    Ok(raw)
}

fn validate_sha256_hex<'a>(raw: &'a str, flag: &str, as_delta_err: bool) -> UpdateResult<&'a str> {
    let trimmed = raw.trim();
    let is_valid = trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
    if !is_valid {
        return Err(cli_error(
            as_delta_err,
            format!("invalid SHA-256 hex digest for `{flag}`"),
        ));
    }
    Ok(trimmed)
}

fn parse_unit_ratio(raw: &str, flag: &str, as_delta_err: bool) -> UpdateResult<f64> {
    let parsed = raw
        .parse::<f64>()
        .map_err(|_| cli_error(as_delta_err, format!("invalid {flag} `{raw}`")))?;
    if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
        return Err(cli_error(
            as_delta_err,
            format!("{flag} must be a finite number in 0.0..=1.0, got `{raw}`"),
        ));
    }
    Ok(parsed)
}

fn push_csv_into(raw: &str, dest: &mut Vec<String>, flag: &str) -> UpdateResult<()> {
    if raw.contains('\0') {
        return Err(UpdateError::InvalidManifest(format!(
            "option `{flag}` must not contain NUL bytes"
        )));
    }
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if item.len() > MAX_ARG_LEN {
            return Err(UpdateError::InvalidManifest(format!(
                "item in `{flag}` exceeds maximum length of {MAX_ARG_LEN} bytes"
            )));
        }
        if item.starts_with('/')
            || item.starts_with('\\')
            || item.split(['/', '\\']).any(|seg| seg == "..")
        {
            return Err(UpdateError::InvalidManifest(format!(
                "invalid relative component `{item}` for `{flag}`"
            )));
        }
        if !dest.iter().any(|existing| existing == item) {
            if dest.len() >= MAX_LIST_ITEMS {
                return Err(UpdateError::InvalidManifest(format!(
                    "too many entries for `{flag}` (max {MAX_LIST_ITEMS})"
                )));
            }
            dest.push(item.to_owned());
        }
    }
    Ok(())
}

fn push_unique_path(dest: &mut Vec<PathBuf>, path: PathBuf, flag: &str) -> UpdateResult<()> {
    if dest.iter().any(|existing| existing == &path) {
        return Ok(());
    }
    if dest.len() >= MAX_LIST_ITEMS {
        return Err(UpdateError::InvalidManifest(format!(
            "too many `{flag}` entries (max {MAX_LIST_ITEMS})"
        )));
    }
    dest.push(path);
    Ok(())
}

fn validate_cli_path(raw: &str, flag: &str, as_delta_err: bool) -> UpdateResult<PathBuf> {
    if raw.len() > MAX_ARG_LEN {
        return Err(cli_error(
            as_delta_err,
            format!("path for `{flag}` exceeds maximum length of {MAX_ARG_LEN} bytes"),
        ));
    }
    if raw.contains('\0') {
        return Err(cli_error(
            as_delta_err,
            format!("path for `{flag}` must not contain NUL bytes"),
        ));
    }
    if raw.trim().is_empty() {
        return Err(cli_error(
            as_delta_err,
            format!("path for `{flag}` must not be empty"),
        ));
    }
    let path = Path::new(raw);
    let has_parent_dir = path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
        || raw.split(['/', '\\']).any(|seg| seg == "..");
    if has_parent_dir {
        return Err(cli_error(
            as_delta_err,
            format!("path traversal (`..`) is not allowed for `{flag}`: `{raw}`"),
        ));
    }
    Ok(path.to_path_buf())
}

fn ensure_no_symlink_parent(path: &Path, flag: &str, as_delta_err: bool) -> UpdateResult<()> {
    let mut cursor = path.parent();
    while let Some(ancestor) = cursor {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                // 允许顶层系统别名（如 macOS 上的 `/tmp`、`/var`），仅拦截其下的符号链接目录
                let is_top_level_root_alias = ancestor.components().count() <= 2;
                if meta.file_type().is_symlink() && !is_top_level_root_alias {
                    return Err(cli_error(
                        as_delta_err,
                        format!(
                            "refusing to traverse symlink parent directory for `{flag}`: {}",
                            ancestor.display()
                        ),
                    ));
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                cursor = ancestor.parent();
            }
            Err(err) => return Err(UpdateError::Io(err)),
        }
    }
    Ok(())
}

fn validate_input_dir_path(path: &Path, flag: &str, as_delta_err: bool) -> UpdateResult<()> {
    ensure_no_symlink_parent(path, flag, as_delta_err)?;
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(cli_error(
            as_delta_err,
            format!(
                "refusing to use symlink directory for `{flag}`: {}",
                path.display()
            ),
        ));
    }
    if !meta.is_dir() {
        return Err(cli_error(
            as_delta_err,
            format!(
                "input path for `{flag}` is not a directory: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn validate_input_file_size(
    path: &Path,
    max_bytes: u64,
    flag: &str,
    as_delta_err: bool,
) -> UpdateResult<u64> {
    ensure_no_symlink_parent(path, flag, as_delta_err)?;
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(cli_error(
            as_delta_err,
            format!(
                "refusing to read symlink file for `{flag}`: {}",
                path.display()
            ),
        ));
    }
    if !meta.is_file() {
        return Err(cli_error(
            as_delta_err,
            format!(
                "input path for `{flag}` is not a regular file: {}",
                path.display()
            ),
        ));
    }
    let len = meta.len();
    if len > max_bytes {
        return Err(cli_error(
            as_delta_err,
            format!(
                "input file for `{flag}` exceeds maximum allowed size of {max_bytes} bytes: {}",
                path.display()
            ),
        ));
    }
    Ok(len)
}

fn validate_output_dir_path(path: &Path, flag: &str, as_delta_err: bool) -> UpdateResult<()> {
    ensure_no_symlink_parent(path, flag, as_delta_err)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(cli_error(
                    as_delta_err,
                    format!(
                        "refusing to write to symlink directory for `{flag}`: {}",
                        path.display()
                    ),
                ));
            }
            if !meta.is_dir() {
                return Err(cli_error(
                    as_delta_err,
                    format!(
                        "output path for `{flag}` is not a directory: {}",
                        path.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(UpdateError::Io(err)),
    }
}

fn validate_output_file_path(path: &Path, flag: &str, as_delta_err: bool) -> UpdateResult<()> {
    ensure_no_symlink_parent(path, flag, as_delta_err)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(cli_error(
                    as_delta_err,
                    format!(
                        "refusing to write through symlink for `{flag}`: {}",
                        path.display()
                    ),
                ));
            }
            if meta.is_dir() {
                return Err(cli_error(
                    as_delta_err,
                    format!(
                        "output path for `{flag}` is a directory: {}",
                        path.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(UpdateError::Io(err)),
    }
}

fn read_bounded_bytes(
    path: &Path,
    max_bytes: u64,
    flag: &str,
    as_delta_err: bool,
) -> UpdateResult<Vec<u8>> {
    let hinted_len = validate_input_file_size(path, max_bytes, flag, as_delta_err)?;
    let file = File::open(path)?;
    let open_meta = file.metadata()?;
    if !open_meta.is_file() {
        return Err(cli_error(
            as_delta_err,
            format!(
                "input path for `{flag}` is not a regular file: {}",
                path.display()
            ),
        ));
    }
    let open_len = open_meta.len();
    if open_len > max_bytes {
        return Err(cli_error(
            as_delta_err,
            format!(
                "input file for `{flag}` exceeds maximum allowed size of {max_bytes} bytes: {}",
                path.display()
            ),
        ));
    }

    let initial_cap = usize::try_from(hinted_len.max(open_len)).unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    let mut reader = file.take(max_bytes.saturating_add(1));
    reader.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(cli_error(
            as_delta_err,
            format!(
                "input file for `{flag}` exceeds maximum allowed size of {max_bytes} bytes: {}",
                path.display()
            ),
        ));
    }
    Ok(buf)
}

fn read_bounded_string(path: &Path, max_bytes: u64, flag: &str) -> UpdateResult<String> {
    let bytes = read_bounded_bytes(path, max_bytes, flag, false)?;
    String::from_utf8(bytes).map_err(|_| {
        UpdateError::InvalidManifest(format!(
            "input file for `{flag}` is not valid UTF-8: {}",
            path.display()
        ))
    })
}

fn write_output_file(path: &Path, bytes: &[u8]) -> UpdateResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn cli_error(as_delta_err: bool, msg: String) -> UpdateError {
    if as_delta_err {
        UpdateError::Delta(msg)
    } else {
        UpdateError::InvalidManifest(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CLI_UNIT_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = CLI_UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "unbound-updater-cli-unit-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn rejects_excessive_arg_count_length_and_nul_bytes() {
        let too_many: Vec<String> = (0..=MAX_CLI_ARGS).map(|i| format!("arg{i}")).collect();
        assert!(run(&too_many).is_err());

        let oversized = vec![String::from("verify-manifest"), "a".repeat(MAX_ARG_LEN + 1)];
        assert!(run(&oversized).is_err());

        let with_nul = vec![
            String::from("verify-manifest"),
            String::from("--manifest"),
            String::from("manifest\0.json"),
        ];
        assert!(run(&with_nul).is_err());
    }

    #[test]
    fn rejects_path_traversal_and_invalid_numeric_or_hash_inputs() {
        assert!(run(&s(&["verify-manifest", "--manifest", "../secret.json"])).is_err());
        assert!(
            run(&s(&[
                "verify-manifest",
                "--manifest",
                r"dir\..\secret.json"
            ]))
            .is_err()
        );
        assert!(
            run(&s(&[
                "generate-delta",
                "--old",
                "a.bin",
                "--new",
                "b.bin",
                "--out",
                "../escape.patch"
            ]))
            .is_err()
        );
        assert!(
            run(&s(&[
                "generate-delta",
                "--old",
                "a.bin",
                "--new",
                "b.bin",
                "--out",
                "out.patch",
                "--threshold",
                "NaN"
            ]))
            .is_err()
        );
        assert!(
            run(&s(&[
                "generate-delta",
                "--old",
                "a.bin",
                "--new",
                "b.bin",
                "--out",
                "out.patch",
                "--threshold",
                "1.5"
            ]))
            .is_err()
        );
        assert!(
            run(&s(&[
                "apply-delta",
                "--old",
                "a.bin",
                "--patch",
                "p.bin",
                "--out",
                "out.bin",
                "--expected-sha256",
                "not-a-valid-sha256"
            ]))
            .is_err()
        );
        assert!(
            run(&s(&[
                "decompress",
                "in.pjlz",
                "out.bin",
                "--max-bytes",
                "999999999999"
            ]))
            .is_err()
        );
    }

    #[test]
    fn bounded_reader_rejects_oversized_files_without_reading_unbounded() {
        let dir = TestDir::new("bounded-read");
        let file_path = dir.path().join("payload.bin");
        fs::write(&file_path, vec![0xAB; 256]).expect("write payload");

        let ok = read_bounded_bytes(&file_path, 256, "--in", true).expect("within bound");
        assert_eq!(ok.len(), 256);

        let err = read_bounded_bytes(&file_path, 128, "--in", true).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum allowed size"));
    }

    #[test]
    fn csv_and_path_helpers_deduplicate_and_reject_traversal() {
        let mut items = Vec::new();
        push_csv_into(
            "runtime, assets, runtime, ",
            &mut items,
            "--immutable-components",
        )
        .expect("push csv");
        assert_eq!(items, vec!["runtime", "assets"]);

        assert!(push_csv_into("../escape", &mut items, "--delta-targets").is_err());
        assert!(push_csv_into("/absolute", &mut items, "--delta-targets").is_err());

        let mut paths = Vec::new();
        push_unique_path(&mut paths, PathBuf::from("a.json"), "--prev-manifest").expect("first");
        push_unique_path(&mut paths, PathBuf::from("a.json"), "--prev-manifest").expect("dup");
        assert_eq!(paths.len(), 1);
    }

    #[test]
    fn generate_delta_supports_identical_old_and_new_path_without_reread() {
        let dir = TestDir::new("same-path");
        let file = dir.path().join("same.bin");
        let out = dir.path().join("same.pjdelta");
        fs::write(&file, b"identical-content-payload-0123456789").expect("write input");

        let args = s(&[
            "generate-delta",
            "--old",
            file.to_str().unwrap(),
            "--new",
            file.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]);
        run(&args).expect("generate delta for identical path");
        assert!(out.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_inputs_outputs_and_parent_directories() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("symlinks");
        let real_file = dir.path().join("real.json");
        fs::write(&real_file, "{}").expect("write real file");
        let link_file = dir.path().join("link.json");
        symlink(&real_file, &link_file).expect("create file symlink");

        // 符号链接输入文件必须被拒绝
        let err_in = run(&s(&[
            "verify-manifest",
            "--manifest",
            link_file.to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(err_in.to_string().contains("symlink"));

        // 符号链接输出文件必须被拒绝
        let real_bin = dir.path().join("bin.dat");
        fs::write(&real_bin, b"hello").expect("write real bin");
        let out_link = dir.path().join("out-link.pjdelta");
        symlink(&real_file, &out_link).expect("create output symlink");
        let err_out = run(&s(&[
            "generate-delta",
            "--old",
            real_bin.to_str().unwrap(),
            "--new",
            real_bin.to_str().unwrap(),
            "--out",
            out_link.to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(err_out.to_string().contains("symlink"));

        // 符号链接父目录必须被拒绝
        let real_subdir = dir.path().join("real-sub");
        fs::create_dir_all(&real_subdir).expect("create real subdir");
        let link_subdir = dir.path().join("link-sub");
        symlink(&real_subdir, &link_subdir).expect("create dir symlink");
        let nested_out = link_subdir.join("nested/out.pjdelta");
        let err_parent = run(&s(&[
            "generate-delta",
            "--old",
            real_bin.to_str().unwrap(),
            "--new",
            real_bin.to_str().unwrap(),
            "--out",
            nested_out.to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(err_parent.to_string().contains("symlink"));
    }
}
