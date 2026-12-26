use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flate2::read::{DeflateDecoder, GzDecoder};
use serde::{Deserialize, Serialize};
use unbound_updater_core::{
    DEFAULT_MAX_OUTPUT_BYTES, ManifestSignatureVerifier, UpdateError, UpdateManifest,
    is_safe_relative_path,
};

use crate::error::{UpdaterError, UpdaterResult};
use crate::handoff::{PORTABLE_MARKER_FILE_NAME, PendingUpdateHandoff};

pub const DEFAULT_MAX_LOCAL_PACKAGE_BYTES: usize = DEFAULT_MAX_OUTPUT_BYTES;

pub const DEFAULT_MAX_LOCAL_PACKAGE_FILES: usize = 4_096;

const STREAM_IO_BUFFER_BYTES: usize = 64 * 1024;

const MAX_ZIP_CENTRAL_DIRECTORY_BYTES: usize = 16 * 1024 * 1024;

const MAX_TAR_METADATA_BYTES: usize = 64 * 1024;

const INITIAL_ENTRY_CAPACITY_CAP: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPackageArchiveFormat {
    Zip,
    TarGz,
}

impl LocalPackageArchiveFormat {
    pub fn detect_from_path(path: &Path) -> UpdaterResult<Self> {
        let lower = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if lower.ends_with(".zip") {
            Ok(Self::Zip)
        } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            Ok(Self::TarGz)
        } else {
            Err(UpdaterError::InvalidConfig(format!(
                "unsupported local package format `{}`: only .zip, .tar.gz, and .tgz archives are supported",
                path.display()
            )))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPackageVerificationLevel {
    SignedManifest,
    HashVerified,
    LocalUnverified,
}

#[derive(Clone)]
pub struct LocalPackageStageRequest {
    pub archive_path: PathBuf,
    pub expected_executable_name: String,
    pub target_version: Option<String>,
    pub app_dir: PathBuf,
    pub updates_dir: PathBuf,
    pub updater_binary: PathBuf,
    pub relaunch_exe: PathBuf,
    pub expected_sha256: Option<String>,
    pub signature_verifier: Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>,
}

impl std::fmt::Debug for LocalPackageStageRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPackageStageRequest")
            .field("archive_path", &self.archive_path)
            .field("expected_executable_name", &self.expected_executable_name)
            .field("target_version", &self.target_version)
            .field("app_dir", &self.app_dir)
            .field("updates_dir", &self.updates_dir)
            .field("has_expected_sha256", &self.expected_sha256.is_some())
            .field("has_signature_verifier", &self.signature_verifier.is_some())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPackageStageReport {
    pub target_version: String,
    pub archive_format: LocalPackageArchiveFormat,
    pub archive_sha256: String,
    pub verification_level: LocalPackageVerificationLevel,
    pub stripped_top_level_dir: Option<String>,
    pub staged_paths: Vec<String>,
    pub skipped_count: usize,
    pub staging_dir: PathBuf,
    pub handoff: PendingUpdateHandoff,
}

type RawArchiveEntry = (String, Vec<u8>, bool);

#[derive(Debug, Clone, Copy)]
struct LocalPackageLimits {
    max_total_bytes: usize,
    max_file_count: usize,
    max_total_entries: usize,
}

impl LocalPackageLimits {
    const DEFAULT: Self = Self {
        max_total_bytes: DEFAULT_MAX_LOCAL_PACKAGE_BYTES,
        max_file_count: DEFAULT_MAX_LOCAL_PACKAGE_FILES,
        max_total_entries: DEFAULT_MAX_LOCAL_PACKAGE_FILES * 4,
    };

    #[cfg(test)]
    const fn for_test(max_total_bytes: usize, max_file_count: usize) -> Self {
        Self {
            max_total_bytes,
            max_file_count,
            max_total_entries: max_file_count.saturating_mul(4),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractedPackageFile {
    pub relative_path: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub executable: bool,
}

pub(crate) struct VerifiedLocalPackage {
    pub archive_format: LocalPackageArchiveFormat,
    pub archive_sha256: String,
    pub target_version: String,
    pub verification_level: LocalPackageVerificationLevel,
    pub stripped_top_level_dir: Option<String>,
    pub files: Vec<ExtractedPackageFile>,
}

pub(crate) fn inspect_and_verify_local_package(
    req: &LocalPackageStageRequest,
) -> UpdaterResult<VerifiedLocalPackage> {
    inspect_and_verify_local_package_with_limits(req, LocalPackageLimits::DEFAULT)
}

fn inspect_and_verify_local_package_with_limits(
    req: &LocalPackageStageRequest,
    limits: LocalPackageLimits,
) -> UpdaterResult<VerifiedLocalPackage> {
    if !req.archive_path.is_file() {
        return Err(UpdaterError::InvalidConfig(format!(
            "local package path `{}` does not exist or is not a regular file",
            req.archive_path.display()
        )));
    }
    let expected_exe = req.expected_executable_name.trim();
    if expected_exe.is_empty() || !is_safe_relative_path(expected_exe) {
        return Err(UpdaterError::InvalidConfig(format!(
            "invalid expected_executable_name `{}`",
            req.expected_executable_name
        )));
    }

    let archive_format = LocalPackageArchiveFormat::detect_from_path(&req.archive_path)?;
    let mut archive_file = File::open(&req.archive_path)?;
    let archive_sha256 = StreamingSha256::hash_reader(&mut archive_file)?;

    let normalized_expected_sha = req
        .expected_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if let Some(ref expected) = normalized_expected_sha
        && archive_sha256 != *expected
    {
        return Err(UpdaterError::CoreUpdate(UpdateError::ChecksumMismatch {
            asset: req.archive_path.display().to_string(),
            expected: expected.clone(),
            actual: archive_sha256,
        }));
    }

    let raw_entries = match archive_format {
        LocalPackageArchiveFormat::Zip => extract_zip_entries_from_file(&mut archive_file, limits)?,
        LocalPackageArchiveFormat::TarGz => {
            extract_tar_gz_entries_from_file(&mut archive_file, limits)?
        }
    };

    if raw_entries.is_empty() {
        return Err(UpdaterError::InvalidConfig(String::from(
            "local package archive contains no regular files",
        )));
    }

    let (stripped_top_level_dir, stripped_entries) = strip_single_top_level_dir(raw_entries);

    let mut files: Vec<ExtractedPackageFile> = Vec::with_capacity(stripped_entries.len());
    for (rel_path, bytes, executable) in stripped_entries {
        if is_portable_marker(&rel_path) {
            continue;
        }
        if !is_safe_relative_path(&rel_path) {
            return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(rel_path)));
        }
        let digest = StreamingSha256::digest_hex(&bytes);
        files.push(ExtractedPackageFile {
            relative_path: rel_path,
            bytes,
            sha256: digest,
            executable,
        });
    }

    let has_expected_exe = files.iter().any(|entry| {
        entry.relative_path.eq_ignore_ascii_case(expected_exe)
            || Path::new(&entry.relative_path)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(expected_exe))
    });
    if !has_expected_exe {
        return Err(UpdaterError::InvalidConfig(format!(
            "local package archive does not contain expected executable `{expected_exe}`"
        )));
    }

    let manifest_entry = files
        .iter()
        .find(|f| f.relative_path.eq_ignore_ascii_case("manifest.json"));

    let (verification_level, target_version) = if let (Some(manifest_file), Some(verifier)) =
        (manifest_entry, req.signature_verifier.as_ref())
    {
        let raw_json = std::str::from_utf8(&manifest_file.bytes).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::InvalidManifest(format!(
                "manifest.json inside local archive is not valid UTF-8: {err}"
            )))
        })?;
        let manifest = UpdateManifest::from_json(raw_json)?;
        manifest.validate()?;
        manifest.verify_signature(verifier.as_ref())?;

        let file_map: BTreeMap<&str, &ExtractedPackageFile> = files
            .iter()
            .map(|f| (f.relative_path.as_str(), f))
            .collect();
        for declared in &manifest.files {
            if is_portable_marker(&declared.path) {
                continue;
            }
            let Some(found) = file_map.get(declared.path.as_str()) else {
                return Err(UpdaterError::CoreUpdate(UpdateError::InvalidManifest(
                    format!(
                        "signed manifest declares `{}` which is missing from archive",
                        declared.path
                    ),
                )));
            };
            if !found.sha256.eq_ignore_ascii_case(declared.sha256.trim()) {
                return Err(UpdaterError::CoreUpdate(UpdateError::ChecksumMismatch {
                    asset: declared.path.clone(),
                    expected: declared.sha256.to_ascii_lowercase(),
                    actual: found.sha256.clone(),
                }));
            }
        }
        (
            LocalPackageVerificationLevel::SignedManifest,
            manifest.version,
        )
    } else if normalized_expected_sha.is_some() {
        let ver = resolve_fallback_version(req.target_version.as_deref());
        (LocalPackageVerificationLevel::HashVerified, ver)
    } else {
        let ver = resolve_fallback_version(req.target_version.as_deref());
        (LocalPackageVerificationLevel::LocalUnverified, ver)
    };

    files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    Ok(VerifiedLocalPackage {
        archive_format,
        archive_sha256,
        target_version,
        verification_level,
        stripped_top_level_dir,
        files,
    })
}

fn resolve_fallback_version(explicit: Option<&str>) -> String {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| String::from("local-import"), ToOwned::to_owned)
}

fn is_portable_marker(rel_path: &str) -> bool {
    Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name == PORTABLE_MARKER_FILE_NAME)
}

fn sanitize_archive_entry_path(raw: &str) -> UpdaterResult<Option<String>> {
    if raw.contains('\0') {
        return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(
            raw.to_string(),
        )));
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    if trimmed.starts_with('/') || trimmed.contains(':') {
        return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(
            raw.to_string(),
        )));
    }
    let clean = trimmed.trim_end_matches('/');
    if clean.is_empty() {
        return Ok(None);
    }
    for segment in clean.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(
                raw.to_string(),
            )));
        }
    }
    if !is_safe_relative_path(clean) {
        return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(
            raw.to_string(),
        )));
    }
    Ok(Some(clean.to_string()))
}

fn strip_single_top_level_dir(
    entries: Vec<RawArchiveEntry>,
) -> (Option<String>, Vec<RawArchiveEntry>) {
    let mut common_root: Option<&str> = None;
    for (path, _, _) in &entries {
        let Some((first, rest)) = path.split_once('/') else {
            return (None, entries);
        };
        if rest.is_empty() {
            return (None, entries);
        }
        match common_root {
            None => common_root = Some(first),
            Some(existing) if existing == first => {}
            Some(_) => return (None, entries),
        }
    }

    let Some(root_name) = common_root.map(ToOwned::to_owned) else {
        return (None, entries);
    };

    let prefix = format!("{root_name}/");
    let stripped = entries
        .into_iter()
        .map(|(path, bytes, exec)| {
            let next = path.strip_prefix(&prefix).unwrap_or(&path).to_string();
            (next, bytes, exec)
        })
        .collect();
    (Some(root_name), stripped)
}

fn extract_zip_entries_from_file(
    archive_file: &mut File,
    limits: LocalPackageLimits,
) -> UpdaterResult<Vec<RawArchiveEntry>> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

    let archive_len = archive_file.metadata()?.len();
    if archive_len < 22 {
        return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
            String::from("invalid ZIP archive: file too small"),
        )));
    }

    let tail_len = archive_len.min(65_557) as usize;
    let tail_start = archive_len - tail_len as u64;
    archive_file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    archive_file.read_exact(&mut tail).map_err(|err| {
        UpdaterError::CoreUpdate(UpdateError::Extract(format!(
            "failed to read ZIP end of central directory: {err}"
        )))
    })?;

    let mut eocd_pos = None;
    let mut pos = tail.len() - 22;
    loop {
        if tail.get(pos..pos + 4) == Some(&EOCD_SIG) {
            let comment_len = read_u16_le(&tail, pos + 20)? as usize;
            if pos + 22 + comment_len == tail.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }

    let eocd = eocd_pos.ok_or_else(|| {
        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
            "invalid ZIP archive: missing End of Central Directory",
        )))
    })?;

    let entry_count = read_u16_le(&tail, eocd + 10)? as usize;
    let cd_size = read_u32_le(&tail, eocd + 12)? as usize;
    let cd_offset = u64::from(read_u32_le(&tail, eocd + 16)?);
    if entry_count > limits.max_total_entries {
        return Err(UpdaterError::CoreUpdate(UpdateError::Extract(format!(
            "ZIP archive entry count {entry_count} exceeds maximum allowed limit {}",
            limits.max_total_entries
        ))));
    }
    if cd_size > MAX_ZIP_CENTRAL_DIRECTORY_BYTES {
        return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
            String::from("ZIP central directory exceeds maximum allowed metadata size"),
        )));
    }
    let cd_end = cd_offset.checked_add(cd_size as u64).ok_or_else(|| {
        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
            "ZIP central directory offset overflow",
        )))
    })?;
    if cd_end > archive_len {
        return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
            String::from("ZIP central directory extends past EOF"),
        )));
    }

    archive_file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd_buf = vec![0u8; cd_size];
    archive_file.read_exact(&mut cd_buf).map_err(|err| {
        UpdaterError::CoreUpdate(UpdateError::Extract(format!(
            "failed to read ZIP central directory: {err}"
        )))
    })?;

    let mut cursor = 0usize;
    let mut out = Vec::new();
    let mut total_extracted: usize = 0;

    for _ in 0..entry_count {
        if cd_buf.get(cursor..cursor + 4) != Some(&CD_SIG) {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("corrupted ZIP central directory header"),
            )));
        }
        let method = read_u16_le(&cd_buf, cursor + 10)?;
        let compressed_size = u64::from(read_u32_le(&cd_buf, cursor + 20)?);
        let uncompressed_size = read_u32_le(&cd_buf, cursor + 24)? as usize;
        let name_len = read_u16_le(&cd_buf, cursor + 28)? as usize;
        let extra_len = read_u16_le(&cd_buf, cursor + 30)? as usize;
        let comment_len = read_u16_le(&cd_buf, cursor + 32)? as usize;
        let external_attr = read_u32_le(&cd_buf, cursor + 38)?;
        let lfh_offset = u64::from(read_u32_le(&cd_buf, cursor + 42)?);

        let name_start = cursor + 46;
        let name_end = name_start.checked_add(name_len).ok_or_else(|| {
            UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                "ZIP entry name length overflow",
            )))
        })?;
        let name_bytes = cd_buf.get(name_start..name_end).ok_or_else(|| {
            UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                "truncated ZIP entry name",
            )))
        })?;
        let raw_name = std::str::from_utf8(name_bytes).map_err(|_| {
            UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                "ZIP entry name is not valid UTF-8",
            )))
        })?;

        cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| {
                UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                    "ZIP central directory cursor overflow",
                )))
            })?;

        let unix_mode = (external_attr >> 16) & 0o170_000;
        if unix_mode == 0o120_000 {
            return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(
                raw_name.to_string(),
            )));
        }

        if raw_name.ends_with('/') || raw_name.ends_with('\\') {
            let _ = sanitize_archive_entry_path(raw_name)?;
            continue;
        }

        let Some(clean_path) = sanitize_archive_entry_path(raw_name)? else {
            continue;
        };

        if out.len() >= limits.max_file_count {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "ZIP archive exceeds maximum allowed file count {}",
                limits.max_file_count
            ))));
        }

        let remaining_bytes = limits.max_total_bytes.saturating_sub(total_extracted);
        if uncompressed_size > remaining_bytes {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("ZIP archive exceeds maximum allowed decompressed size"),
            )));
        }

        let lfh_end = lfh_offset.checked_add(30).ok_or_else(|| {
            UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                "ZIP local file header offset overflow",
            )))
        })?;
        if lfh_end > archive_len {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("truncated ZIP local file header"),
            )));
        }

        archive_file.seek(SeekFrom::Start(lfh_offset))?;
        let mut lfh_hdr = [0u8; 30];
        archive_file.read_exact(&mut lfh_hdr).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "failed to read ZIP local file header: {err}"
            )))
        })?;
        if lfh_hdr[0..4] != LFH_SIG {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("corrupted ZIP local file header"),
            )));
        }
        let lfh_name_len = u64::from(read_u16_le(&lfh_hdr, 26)?);
        let lfh_extra_len = u64::from(read_u16_le(&lfh_hdr, 28)?);
        let data_start = lfh_end
            .checked_add(lfh_name_len)
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| {
                UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                    "ZIP local file data offset overflow",
                )))
            })?;
        let data_end = data_start.checked_add(compressed_size).ok_or_else(|| {
            UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                "ZIP compressed entry size overflow",
            )))
        })?;
        if data_end > archive_len {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("truncated ZIP entry data"),
            )));
        }

        archive_file.seek(SeekFrom::Start(data_start))?;
        let data = match method {
            0 => {
                let store_size = usize::try_from(compressed_size).map_err(|_| {
                    UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                        "ZIP archive exceeds maximum allowed decompressed size",
                    )))
                })?;
                if store_size > remaining_bytes {
                    return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                        String::from("ZIP archive exceeds maximum allowed decompressed size"),
                    )));
                }
                read_exact_bounded(
                    archive_file,
                    store_size,
                    remaining_bytes,
                    "truncated ZIP entry data",
                )?
            }
            8 => {
                let entry_reader = archive_file.take(compressed_size);
                let mut decoder = DeflateDecoder::new(BufReader::with_capacity(
                    STREAM_IO_BUFFER_BYTES,
                    entry_reader,
                ));
                read_bounded(&mut decoder, remaining_bytes)?
            }
            other => {
                return Err(UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                    "unsupported ZIP compression method {other} for `{clean_path}`"
                ))));
            }
        };

        total_extracted = total_extracted.saturating_add(data.len());
        let is_executable = ((external_attr >> 16) & 0o111) != 0;
        out.push((clean_path, data, is_executable));
    }

    Ok(out)
}

fn extract_tar_gz_entries_from_file(
    archive_file: &mut File,
    limits: LocalPackageLimits,
) -> UpdaterResult<Vec<RawArchiveEntry>> {
    archive_file.seek(SeekFrom::Start(0))?;
    let buffered = BufReader::with_capacity(STREAM_IO_BUFFER_BYTES, archive_file);
    let gz = GzDecoder::new(buffered);

    let max_tar_stream_bytes = (limits.max_total_bytes as u64)
        .saturating_add((limits.max_total_entries as u64).saturating_mul(1024))
        .max(64 * 1024);
    let mut reader = BoundedReader::new(gz, max_tar_stream_bytes);

    let mut out = Vec::new();
    let mut total_extracted: usize = 0;
    let mut total_entries: usize = 0;
    let mut pending_long_name: Option<String> = None;

    while let Some(header) = read_tar_header(&mut reader)? {
        if header.iter().all(|&b| b == 0) {
            break;
        }

        total_entries += 1;
        if total_entries > limits.max_total_entries {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "TAR archive entry count exceeds maximum allowed limit {}",
                limits.max_total_entries
            ))));
        }

        let size = parse_tar_octal(&header[124..136])?;
        let mode = parse_tar_octal(&header[100..108]).unwrap_or(0);
        let typeflag = header[156];

        let padded = size.div_ceil(512).checked_mul(512).ok_or_else(|| {
            UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                "TAR entry size overflow",
            )))
        })?;
        let padding = padded - size;

        match typeflag {
            b'L' => {
                let meta_size = usize::try_from(size)
                    .ok()
                    .filter(|&n| n <= MAX_TAR_METADATA_BYTES)
                    .ok_or_else(|| {
                        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                            "GNU TAR long name exceeds maximum allowed metadata size",
                        )))
                    })?;
                let entry_data = read_exact_bounded(
                    &mut reader,
                    meta_size,
                    MAX_TAR_METADATA_BYTES,
                    "truncated TAR entry payload",
                )?;
                discard_exact(&mut reader, padding)?;
                let raw = std::str::from_utf8(&entry_data)
                    .map_err(|_| {
                        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                            "GNU TAR long name is not valid UTF-8",
                        )))
                    })?
                    .trim_end_matches('\0');
                pending_long_name = Some(raw.to_string());
            }
            b'x' => {
                let meta_size = usize::try_from(size)
                    .ok()
                    .filter(|&n| n <= MAX_TAR_METADATA_BYTES)
                    .ok_or_else(|| {
                        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                            "PAX TAR header exceeds maximum allowed metadata size",
                        )))
                    })?;
                let entry_data = read_exact_bounded(
                    &mut reader,
                    meta_size,
                    MAX_TAR_METADATA_BYTES,
                    "truncated TAR entry payload",
                )?;
                discard_exact(&mut reader, padding)?;
                if let Some(pax_path) = parse_pax_path(&entry_data) {
                    pending_long_name = Some(pax_path);
                }
            }
            b'g' => {
                discard_exact(&mut reader, padded)?;
            }
            b'1' | b'2' => {
                let raw_name = pending_long_name
                    .take()
                    .unwrap_or_else(|| parse_tar_name(&header));
                return Err(UpdaterError::CoreUpdate(UpdateError::UnsafePath(raw_name)));
            }
            b'5' => {
                let raw_name = pending_long_name
                    .take()
                    .unwrap_or_else(|| parse_tar_name(&header));
                let _ = sanitize_archive_entry_path(&raw_name)?;
                discard_exact(&mut reader, padded)?;
            }
            b'0' | 0 => {
                let raw_name = pending_long_name
                    .take()
                    .unwrap_or_else(|| parse_tar_name(&header));
                let Some(clean_path) = sanitize_archive_entry_path(&raw_name)? else {
                    discard_exact(&mut reader, padded)?;
                    continue;
                };
                if out.len() >= limits.max_file_count {
                    return Err(UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                        "TAR archive exceeds maximum allowed file count {}",
                        limits.max_file_count
                    ))));
                }
                let remaining_bytes = limits.max_total_bytes.saturating_sub(total_extracted);
                let file_size = usize::try_from(size)
                    .ok()
                    .filter(|&n| n <= remaining_bytes)
                    .ok_or_else(|| {
                        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
                            "TAR archive exceeds maximum allowed decompressed size",
                        )))
                    })?;
                let data = read_exact_bounded(
                    &mut reader,
                    file_size,
                    remaining_bytes,
                    "truncated TAR entry payload",
                )?;
                discard_exact(&mut reader, padding)?;
                total_extracted = total_extracted.saturating_add(data.len());
                let is_executable = (mode & 0o111) != 0;
                out.push((clean_path, data, is_executable));
            }
            _ => {
                let _ = pending_long_name.take();
                discard_exact(&mut reader, padded)?;
            }
        }
    }

    Ok(out)
}

struct BoundedReader<R> {
    inner: R,
    read_bytes: u64,
    max_bytes: u64,
}

impl<R> BoundedReader<R> {
    const fn new(inner: R, max_bytes: u64) -> Self {
        Self {
            inner,
            read_bytes: 0,
            max_bytes,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let next = self.read_bytes.saturating_add(n as u64);
        if next > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "local archive exceeds maximum allowed decompressed size",
            ));
        }
        self.read_bytes = next;
        Ok(n)
    }
}

fn read_tar_header<R: Read>(reader: &mut R) -> UpdaterResult<Option<[u8; 512]>> {
    let mut header = [0u8; 512];
    let mut filled = 0usize;
    while filled < header.len() {
        let n = reader.read(&mut header[filled..]).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "failed to decompress local archive: {err}"
            )))
        })?;
        if n == 0 {
            return Ok(None);
        }
        filled += n;
    }
    Ok(Some(header))
}

fn discard_exact<R: Read>(reader: &mut R, mut remaining: u64) -> UpdaterResult<()> {
    let mut scratch = [0u8; 8 * 1024];
    while remaining > 0 {
        let to_read = remaining.min(scratch.len() as u64) as usize;
        let n = reader.read(&mut scratch[..to_read]).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "failed to decompress local archive: {err}"
            )))
        })?;
        if n == 0 {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("truncated TAR entry payload"),
            )));
        }
        remaining -= n as u64;
    }
    Ok(())
}

fn read_exact_bounded<R: Read>(
    reader: &mut R,
    exact_bytes: usize,
    max_bytes: usize,
    eof_message: &str,
) -> UpdaterResult<Vec<u8>> {
    if exact_bytes > max_bytes {
        return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
            String::from("local archive exceeds maximum allowed decompressed size"),
        )));
    }
    let mut out = Vec::with_capacity(exact_bytes.min(INITIAL_ENTRY_CAPACITY_CAP));
    let mut buf = [0u8; 32 * 1024];
    let mut remaining = exact_bytes;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        let n = reader.read(&mut buf[..to_read]).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "failed to decompress local archive: {err}"
            )))
        })?;
        if n == 0 {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                eof_message.to_string(),
            )));
        }
        out.extend_from_slice(&buf[..n]);
        remaining -= n;
    }
    Ok(out)
}

fn parse_tar_name(header: &[u8]) -> String {
    let name = cstr_from_slice(&header[0..100]);
    let prefix = cstr_from_slice(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

fn cstr_from_slice(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn parse_tar_octal(slice: &[u8]) -> UpdaterResult<u64> {
    let raw = cstr_from_slice(slice);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|err| {
        UpdaterError::CoreUpdate(UpdateError::Extract(format!(
            "invalid TAR octal field `{trimmed}`: {err}"
        )))
    })
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(data).ok()?;
    for line in text.lines() {
        if let Some((_, kv)) = line.split_once(' ')
            && let Some(path) = kv.strip_prefix("path=")
        {
            return Some(path.to_string());
        }
    }
    None
}

fn read_bounded<R: Read>(reader: &mut R, max_bytes: usize) -> UpdaterResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|err| {
            UpdaterError::CoreUpdate(UpdateError::Extract(format!(
                "failed to decompress local archive: {err}"
            )))
        })?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(UpdaterError::CoreUpdate(UpdateError::Extract(
                String::from("local archive exceeds maximum allowed decompressed size"),
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> UpdaterResult<u16> {
    let slice = bytes.get(offset..offset + 2).ok_or_else(|| {
        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
            "unexpected EOF while reading ZIP u16 field",
        )))
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> UpdaterResult<u32> {
    let slice = bytes.get(offset..offset + 4).ok_or_else(|| {
        UpdaterError::CoreUpdate(UpdateError::Extract(String::from(
            "unexpected EOF while reading ZIP u32 field",
        )))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

struct StreamingSha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl StreamingSha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    const fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.block_len > 0 {
            let needed = 64 - self.block_len;
            if data.len() < needed {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..64].copy_from_slice(&data[..needed]);
            let full = self.block;
            self.compress_block(&full);
            self.block_len = 0;
            data = &data[needed..];
        }

        let (chunks, remainder) = data.as_chunks::<64>();
        for chunk in chunks {
            self.compress_block(chunk);
        }

        if !remainder.is_empty() {
            self.block[..remainder.len()].copy_from_slice(remainder);
            self.block_len = remainder.len();
        }
    }

    fn compress_block(&mut self, chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let full = self.block;
            self.compress_block(&full);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let final_block = self.block;
        self.compress_block(&final_block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }

    fn digest_hex(data: &[u8]) -> String {
        let mut hasher = Self::new();
        hasher.update(data);
        hasher.finalize_hex()
    }

    fn hash_reader<R: Read>(reader: &mut R) -> io::Result<String> {
        let mut hasher = Self::new();
        let mut buf = vec![0u8; STREAM_IO_BUFFER_BYTES];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize_hex())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder};
    use unbound_updater_core::sha256_hex;

    use super::*;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "unbound-updater-local-pkg-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn build_zip(entries: &[(&str, &[u8], bool, bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data, deflate, executable) in entries {
            let lfh_offset = out.len() as u32;
            let (method, payload): (u16, Vec<u8>) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).expect("deflate write");
                (8, enc.finish().expect("deflate finish"))
            } else {
                (0, data.to_vec())
            };
            let name_bytes = name.as_bytes();
            let comp_len = payload.len() as u32;
            let uncomp_len = data.len() as u32;
            let ext_attr: u32 = if executable {
                0o100_755 << 16
            } else {
                0o100_644 << 16
            };

            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&uncomp_len.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&0x031eu16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&comp_len.to_le_bytes());
            central.extend_from_slice(&uncomp_len.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&ext_attr.to_le_bytes());
            central.extend_from_slice(&lfh_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);

        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn build_tar_gz(entries: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(name, data, typeflag) in entries {
            let mut header = [0u8; 512];
            let name_bytes = name.as_bytes();
            header[..name_bytes.len()].copy_from_slice(name_bytes);
            header[100..108].copy_from_slice(b"0000755\0");
            let size_octal = format!("{:011o}\0", data.len());
            header[124..136].copy_from_slice(size_octal.as_bytes());
            header[156] = typeflag;
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar.extend(std::iter::repeat_n(0u8, 512 - rem));
            }
        }
        tar.extend_from_slice(&[0u8; 1024]);

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar).expect("gz write");
        gz.finish().expect("gz finish")
    }

    fn base_request(dir: &Path, archive_path: PathBuf) -> LocalPackageStageRequest {
        LocalPackageStageRequest {
            archive_path,
            expected_executable_name: String::from("app.exe"),
            target_version: Some(String::from("2.0.0")),
            app_dir: dir.join("app"),
            updates_dir: dir.join("updates"),
            updater_binary: dir.join("updater.exe"),
            relaunch_exe: dir.join("app/app.exe"),
            expected_sha256: None,
            signature_verifier: None,
        }
    }

    #[test]
    fn streaming_sha256_matches_core_sha256_across_block_boundaries() {
        for len in [0usize, 1, 55, 56, 63, 64, 65, 119, 120, 128, 70_000] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
                .collect();
            let expected = sha256_hex(&data);
            assert_eq!(StreamingSha256::digest_hex(&data), expected);

            let mut hasher = StreamingSha256::new();
            for chunk in data.chunks(17) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finalize_hex(), expected);
        }
    }

    #[test]
    fn zip_enforces_total_decompressed_bytes_and_file_count_quotas() {
        let dir = TestTempDir::new("zip-quota");

        let big_payload = vec![b'A'; 4096];
        let zip_bytes = build_zip(&[
            ("pkg/app.exe", &big_payload, true, true),
            ("pkg/extra.bin", &big_payload, true, false),
        ]);
        let zip_path = dir.path.join("bomb.zip");
        fs::write(&zip_path, &zip_bytes).expect("write zip");

        let mut req = base_request(&dir.path, zip_path);
        req.expected_sha256 = Some(sha256_hex(&zip_bytes));

        let err = inspect_and_verify_local_package_with_limits(
            &req,
            LocalPackageLimits::for_test(4096, 16),
        )
        .err()
        .expect("exceeding total byte quota must fail");
        assert!(matches!(
            err,
            UpdaterError::CoreUpdate(UpdateError::Extract(_))
        ));

        let many_bytes = build_zip(&[
            ("app.exe", b"bin", false, true),
            ("a.txt", b"1", false, false),
            ("b.txt", b"2", false, false),
            ("c.txt", b"3", false, false),
        ]);
        let many_path = dir.path.join("many.zip");
        fs::write(&many_path, &many_bytes).expect("write many zip");
        let req_many = base_request(&dir.path, many_path);

        let err_count = inspect_and_verify_local_package_with_limits(
            &req_many,
            LocalPackageLimits::for_test(64 * 1024, 3),
        )
        .err()
        .expect("exceeding file count quota must fail");
        assert!(matches!(
            err_count,
            UpdaterError::CoreUpdate(UpdateError::Extract(_))
        ));

        let ok = inspect_and_verify_local_package_with_limits(
            &req_many,
            LocalPackageLimits::for_test(6, 4),
        )
        .expect("exact quota boundary should pass");
        assert_eq!(ok.files.len(), 4);
    }

    #[test]
    fn tar_gz_enforces_streaming_quotas_and_rejects_symlink_or_hash_mismatch() {
        let dir = TestTempDir::new("targz-quota");

        let payload = vec![b'Z'; 2048];
        let tgz_bytes = build_tar_gz(&[
            ("pkg/app.exe", &payload, b'0'),
            ("pkg/data.bin", &payload, b'0'),
        ]);
        let tgz_path = dir.path.join("pkg.tar.gz");
        fs::write(&tgz_path, &tgz_bytes).expect("write tgz");

        let mut req = base_request(&dir.path, tgz_path.clone());
        req.expected_sha256 = Some(sha256_hex(&tgz_bytes));

        let err = inspect_and_verify_local_package_with_limits(
            &req,
            LocalPackageLimits::for_test(2048, 16),
        )
        .err()
        .expect("exceeding tar.gz byte quota must fail");
        assert!(matches!(
            err,
            UpdaterError::CoreUpdate(UpdateError::Extract(_))
        ));

        let many_tgz = build_tar_gz(&[
            ("app.exe", b"exe", b'0'),
            ("f1.txt", b"a", b'0'),
            ("f2.txt", b"b", b'0'),
        ]);
        let many_path = dir.path.join("many.tgz");
        fs::write(&many_path, &many_tgz).expect("write many tgz");
        let req_many = base_request(&dir.path, many_path);

        let err_count = inspect_and_verify_local_package_with_limits(
            &req_many,
            LocalPackageLimits::for_test(64 * 1024, 2),
        )
        .err()
        .expect("exceeding tar.gz file count quota must fail");
        assert!(matches!(
            err_count,
            UpdaterError::CoreUpdate(UpdateError::Extract(_))
        ));

        let corrupt_path = dir.path.join("corrupt.tar.gz");
        fs::write(&corrupt_path, b"not-a-valid-gzip-stream").expect("write corrupt");
        let mut req_bad_hash = base_request(&dir.path, corrupt_path);
        req_bad_hash.expected_sha256 = Some("0".repeat(64));
        let err_hash = inspect_and_verify_local_package_with_limits(
            &req_bad_hash,
            LocalPackageLimits::DEFAULT,
        )
        .err()
        .expect("hash mismatch must fail before decompression");
        assert!(matches!(
            err_hash,
            UpdaterError::CoreUpdate(UpdateError::ChecksumMismatch { .. })
        ));
    }
}
