use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::archive::{is_safe_relative_path, sanitize_relative_path};
use crate::checksum::{ChecksumVerifier, sha256_file, sha256_file_and_len, sha256_hex};
use crate::delta::{
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_PATCH_THRESHOLD, DELTA_ALGORITHM_V1, apply_delta,
    compress_bytes, decompress_bytes, generate_delta_with_threshold,
};
use crate::error::{UpdateError, UpdateResult};
use crate::json::{JsonValue, parse_json};
use crate::layout::{FileReplacement, apply_file_transaction};
use crate::source::ReleaseSource;
use crate::version::SemVer;

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

pub const MAX_MANIFEST_JSON_BYTES: usize = 16 * 1024 * 1024;

pub const MAX_MANIFEST_FILES: usize = 16_384;

pub const MAX_DELTAS_PER_FILE: usize = 64;

pub const MAX_RELEASE_NOTES_BYTES: usize = 64 * 1024;

static DELTA_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullPackage {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub compression: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSpec {
    pub id: String,
    pub immutable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub executable: bool,
    pub component: String,
    pub archive_url: String,
    pub archive_sha256: String,
    pub archive_size: u64,
    pub compression: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaPatch {
    pub target_path: String,
    pub from_version: String,
    pub from_sha256: String,
    pub target_sha256: String,
    pub algorithm: String,
    pub patch_url: String,
    pub patch_sha256: String,
    pub patch_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub version: String,
    pub channel: String,
    pub platform: String,
    pub published_at: String,
    pub full_package: Option<FullPackage>,
    pub components: Vec<ComponentSpec>,
    pub files: Vec<ManifestFile>,
    pub deltas: Vec<DeltaPatch>,
    pub removed_files: Vec<String>,
    pub min_launcher_version: Option<String>,
    pub release_notes: Option<String>,
    pub signature_ed25519_hex: Option<String>,
}

pub trait ManifestSignatureVerifier {
    fn verify(&self, canonical_payload: &[u8], signature_hex: &str) -> UpdateResult<()>;
}

impl UpdateManifest {
    #[must_use]
    pub fn to_json_pretty(&self) -> String {
        self.to_json_value(true).to_pretty_string()
    }

    #[must_use]
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        self.to_json_value(false).to_compact_string().into_bytes()
    }

    pub fn from_json(raw: &str) -> UpdateResult<Self> {
        if raw.len() > MAX_MANIFEST_JSON_BYTES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest JSON size {} exceeds safety limit {MAX_MANIFEST_JSON_BYTES}",
                raw.len()
            )));
        }
        let root = parse_json(raw).map_err(UpdateError::InvalidManifest)?;
        let map = root.as_object_map().map_err(UpdateError::InvalidManifest)?;

        let schema_u64 = required_u64(&map, "schema_version")?;
        let schema_version = u32::try_from(schema_u64)
            .map_err(|_| UpdateError::InvalidManifest(String::from("schema_version out of u32")))?;
        let version = required_string(&map, "version")?;
        let channel = required_string(&map, "channel")?;
        let platform = required_string(&map, "platform")?;
        let published_at = required_string(&map, "published_at")?;

        let full_package = match map.get("full_package") {
            None | Some(JsonValue::Null) => None,
            Some(val) => {
                let pkg = val.as_object_map().map_err(UpdateError::InvalidManifest)?;
                let compression = optional_string(&pkg, "compression")?
                    .or(optional_string(&pkg, "format")?)
                    .unwrap_or_else(|| String::from("none"));
                Some(FullPackage {
                    url: required_string(&pkg, "url")?,
                    sha256: required_string(&pkg, "sha256")?,
                    size: required_u64(&pkg, "size")?,
                    compression,
                })
            }
        };

        let mut components = Vec::new();
        if let Some(comp_val) = map.get("components")
            && !matches!(comp_val, JsonValue::Null)
        {
            let comp_arr = comp_val.as_array().map_err(UpdateError::InvalidManifest)?;
            if comp_arr.len() > MAX_MANIFEST_FILES {
                return Err(UpdateError::InvalidManifest(format!(
                    "manifest components count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                    comp_arr.len()
                )));
            }
            components.reserve(comp_arr.len());
            for item in comp_arr {
                let obj = item.as_object_map().map_err(UpdateError::InvalidManifest)?;
                components.push(ComponentSpec {
                    id: required_string(&obj, "id")?,
                    immutable: optional_bool(&obj, "immutable")?.unwrap_or(false),
                });
            }
        }

        let files_val = map
            .get("files")
            .ok_or_else(|| UpdateError::InvalidManifest(String::from("missing field `files`")))?;
        let files_arr = files_val.as_array().map_err(UpdateError::InvalidManifest)?;
        if files_arr.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                files_arr.len()
            )));
        }
        let mut files = Vec::with_capacity(files_arr.len());
        for item in files_arr {
            let obj = item.as_object_map().map_err(UpdateError::InvalidManifest)?;
            files.push(ManifestFile {
                path: required_string(&obj, "path")?,
                sha256: required_string(&obj, "sha256")?,
                size: required_u64(&obj, "size")?,
                executable: required_bool(&obj, "executable")?,
                component: required_string(&obj, "component")?,
                archive_url: required_string(&obj, "archive_url")?,
                archive_sha256: required_string(&obj, "archive_sha256")?,
                archive_size: required_u64(&obj, "archive_size")?,
                compression: required_string(&obj, "compression")?,
            });
        }

        let mut deltas = Vec::new();
        if let Some(deltas_val) = map.get("deltas")
            && !matches!(deltas_val, JsonValue::Null)
        {
            let deltas_arr = deltas_val
                .as_array()
                .map_err(UpdateError::InvalidManifest)?;
            let max_total_deltas = files.len().saturating_mul(MAX_DELTAS_PER_FILE);
            if deltas_arr.len() > max_total_deltas {
                return Err(UpdateError::InvalidManifest(format!(
                    "manifest deltas count {} exceeds safety limit {max_total_deltas} ({MAX_DELTAS_PER_FILE} per file)",
                    deltas_arr.len()
                )));
            }
            deltas.reserve(deltas_arr.len());
            for item in deltas_arr {
                let obj = item.as_object_map().map_err(UpdateError::InvalidManifest)?;
                let target_path = match optional_string(&obj, "target_path")? {
                    Some(p) => p,
                    None => required_string(&obj, "path")?,
                };
                deltas.push(DeltaPatch {
                    target_path,
                    from_version: required_string(&obj, "from_version")?,
                    from_sha256: required_string(&obj, "from_sha256")?,
                    target_sha256: required_string(&obj, "target_sha256")?,
                    algorithm: required_string(&obj, "algorithm")?,
                    patch_url: required_string(&obj, "patch_url")?,
                    patch_sha256: required_string(&obj, "patch_sha256")?,
                    patch_size: required_u64(&obj, "patch_size")?,
                });
            }
        }

        let mut removed_files = Vec::new();
        if let Some(rem_val) = map.get("removed_files")
            && !matches!(rem_val, JsonValue::Null)
        {
            let rem_arr = rem_val.as_array().map_err(UpdateError::InvalidManifest)?;
            if rem_arr.len() > MAX_MANIFEST_FILES {
                return Err(UpdateError::InvalidManifest(format!(
                    "manifest removed_files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                    rem_arr.len()
                )));
            }
            removed_files.reserve(rem_arr.len());
            for item in rem_arr {
                removed_files.push(
                    item.as_str()
                        .map_err(UpdateError::InvalidManifest)?
                        .to_string(),
                );
            }
        }

        let min_launcher_version = optional_string(&map, "min_launcher_version")?;
        let release_notes =
            optional_string(&map, "release_notes")?.filter(|notes| !notes.trim().is_empty());
        let signature_ed25519_hex = optional_string(&map, "signature_ed25519_hex")?;

        let manifest = Self {
            schema_version,
            version,
            channel,
            platform,
            published_at,
            full_package,
            components,
            files,
            deltas,
            removed_files,
            min_launcher_version,
            release_notes,
            signature_ed25519_hex,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> UpdateResult<()> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported schema_version {}, expected {MANIFEST_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        SemVer::parse(&self.version)?;
        if self.channel.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "manifest channel must not be empty",
            )));
        }
        if self.platform.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "manifest platform must not be empty",
            )));
        }
        if self.published_at.trim().is_empty() {
            return Err(UpdateError::InvalidManifest(String::from(
                "manifest published_at must not be empty",
            )));
        }

        if let Some(pkg) = &self.full_package {
            if pkg.url.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(String::from(
                    "full_package.url must not be empty",
                )));
            }
            validate_sha256_hex("full_package.sha256", &pkg.sha256)?;
        }

        if self.components.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest components count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                self.components.len()
            )));
        }
        if self.files.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                self.files.len()
            )));
        }
        if self.removed_files.len() > MAX_MANIFEST_FILES {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest removed_files count {} exceeds safety limit {MAX_MANIFEST_FILES}",
                self.removed_files.len()
            )));
        }
        let max_total_deltas = self.files.len().saturating_mul(MAX_DELTAS_PER_FILE);
        if self.deltas.len() > max_total_deltas {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest deltas count {} exceeds safety limit {max_total_deltas} ({MAX_DELTAS_PER_FILE} per file)",
                self.deltas.len()
            )));
        }

        let mut file_map: BTreeMap<String, &ManifestFile> = BTreeMap::new();
        for file in &self.files {
            let norm = validate_manifest_path(&file.path)?;
            if file_map.insert(norm.clone(), file).is_some() {
                return Err(UpdateError::InvalidManifest(format!(
                    "duplicate file path in manifest: `{norm}`"
                )));
            }
            validate_sha256_hex(&file.path, &file.sha256)?;
            validate_sha256_hex(&file.archive_url, &file.archive_sha256)?;
            if file.archive_url.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty archive_url for `{}`",
                    file.path
                )));
            }
            if file.component.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty component for `{}`",
                    file.path
                )));
            }
            if !matches!(file.compression.as_str(), "none" | "lz") {
                return Err(UpdateError::InvalidManifest(format!(
                    "unsupported file compression `{}` for `{}`",
                    file.compression, file.path
                )));
            }
        }

        let mut removed_set = BTreeSet::new();
        for rem in &self.removed_files {
            let norm = validate_manifest_path(rem)?;
            if !removed_set.insert(norm.clone()) {
                return Err(UpdateError::InvalidManifest(format!(
                    "duplicate path in removed_files: `{norm}`"
                )));
            }
            if file_map.contains_key(&norm) {
                return Err(UpdateError::InvalidManifest(format!(
                    "path `{norm}` cannot appear in both files and removed_files"
                )));
            }
        }

        let mut deltas_per_file: BTreeMap<String, usize> = BTreeMap::new();
        for delta in &self.deltas {
            let norm = validate_manifest_path(&delta.target_path)?;
            let Some(target_file) = file_map.get(&norm) else {
                return Err(UpdateError::InvalidManifest(format!(
                    "delta target_path `{norm}` does not exist in files"
                )));
            };
            let count = deltas_per_file.entry(norm.clone()).or_insert(0);
            *count += 1;
            if *count > MAX_DELTAS_PER_FILE {
                return Err(UpdateError::InvalidManifest(format!(
                    "delta count for `{norm}` exceeds safety limit {MAX_DELTAS_PER_FILE}"
                )));
            }
            validate_sha256_hex("delta.from_sha256", &delta.from_sha256)?;
            validate_sha256_hex("delta.target_sha256", &delta.target_sha256)?;
            validate_sha256_hex("delta.patch_sha256", &delta.patch_sha256)?;
            if !delta
                .target_sha256
                .eq_ignore_ascii_case(&target_file.sha256)
            {
                return Err(UpdateError::InvalidManifest(format!(
                    "delta target_sha256 for `{norm}` does not match files entry"
                )));
            }
            if delta.algorithm.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty delta algorithm for `{norm}`"
                )));
            }
            if delta.patch_url.trim().is_empty() {
                return Err(UpdateError::InvalidManifest(format!(
                    "empty patch_url for `{norm}`"
                )));
            }
        }

        if let Some(min_launcher) = &self.min_launcher_version {
            SemVer::parse(min_launcher).map_err(|err| {
                UpdateError::InvalidManifest(format!("invalid min_launcher_version: {err}"))
            })?;
        }

        if let Some(notes) = &self.release_notes
            && notes.len() > MAX_RELEASE_NOTES_BYTES
        {
            return Err(UpdateError::InvalidManifest(format!(
                "manifest release_notes length {} exceeds safety limit {MAX_RELEASE_NOTES_BYTES}",
                notes.len()
            )));
        }

        if let Some(sig) = &self.signature_ed25519_hex {
            let trimmed = sig.trim();
            if trimmed.len() != 128 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(UpdateError::Signature(String::from(
                    "signature_ed25519_hex must be a 128-character hex string",
                )));
            }
        }

        Ok(())
    }

    pub fn verify_signature(&self, verifier: &dyn ManifestSignatureVerifier) -> UpdateResult<()> {
        let Some(sig) = &self.signature_ed25519_hex else {
            return Err(UpdateError::Signature(String::from(
                "manifest does not contain signature_ed25519_hex",
            )));
        };
        let payload = self.canonical_signing_bytes();
        verifier.verify(&payload, sig)
    }

    fn to_json_value(&self, include_signature: bool) -> JsonValue {
        let mut root = vec![
            (
                String::from("schema_version"),
                JsonValue::Uint(u64::from(self.schema_version)),
            ),
            (
                String::from("version"),
                JsonValue::String(self.version.clone()),
            ),
            (
                String::from("channel"),
                JsonValue::String(self.channel.clone()),
            ),
            (
                String::from("platform"),
                JsonValue::String(self.platform.clone()),
            ),
            (
                String::from("published_at"),
                JsonValue::String(self.published_at.clone()),
            ),
        ];

        if let Some(pkg) = &self.full_package {
            root.push((
                String::from("full_package"),
                JsonValue::Object(vec![
                    (String::from("url"), JsonValue::String(pkg.url.clone())),
                    (
                        String::from("sha256"),
                        JsonValue::String(pkg.sha256.to_ascii_lowercase()),
                    ),
                    (String::from("size"), JsonValue::Uint(pkg.size)),
                    (
                        String::from("compression"),
                        JsonValue::String(pkg.compression.clone()),
                    ),
                ]),
            ));
        }

        if !self.components.is_empty() {
            let items = self
                .components
                .iter()
                .map(|c| {
                    JsonValue::Object(vec![
                        (String::from("id"), JsonValue::String(c.id.clone())),
                        (String::from("immutable"), JsonValue::Bool(c.immutable)),
                    ])
                })
                .collect();
            root.push((String::from("components"), JsonValue::Array(items)));
        }

        let file_items = self
            .files
            .iter()
            .map(|f| {
                JsonValue::Object(vec![
                    (String::from("path"), JsonValue::String(f.path.clone())),
                    (
                        String::from("sha256"),
                        JsonValue::String(f.sha256.to_ascii_lowercase()),
                    ),
                    (String::from("size"), JsonValue::Uint(f.size)),
                    (String::from("executable"), JsonValue::Bool(f.executable)),
                    (
                        String::from("component"),
                        JsonValue::String(f.component.clone()),
                    ),
                    (
                        String::from("archive_url"),
                        JsonValue::String(f.archive_url.clone()),
                    ),
                    (
                        String::from("archive_sha256"),
                        JsonValue::String(f.archive_sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("archive_size"),
                        JsonValue::Uint(f.archive_size),
                    ),
                    (
                        String::from("compression"),
                        JsonValue::String(f.compression.clone()),
                    ),
                ])
            })
            .collect();
        root.push((String::from("files"), JsonValue::Array(file_items)));

        let delta_items = self
            .deltas
            .iter()
            .map(|d| {
                JsonValue::Object(vec![
                    (
                        String::from("target_path"),
                        JsonValue::String(d.target_path.clone()),
                    ),
                    (
                        String::from("from_version"),
                        JsonValue::String(d.from_version.clone()),
                    ),
                    (
                        String::from("from_sha256"),
                        JsonValue::String(d.from_sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("target_sha256"),
                        JsonValue::String(d.target_sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("algorithm"),
                        JsonValue::String(d.algorithm.clone()),
                    ),
                    (
                        String::from("patch_url"),
                        JsonValue::String(d.patch_url.clone()),
                    ),
                    (
                        String::from("patch_sha256"),
                        JsonValue::String(d.patch_sha256.to_ascii_lowercase()),
                    ),
                    (String::from("patch_size"), JsonValue::Uint(d.patch_size)),
                ])
            })
            .collect();
        root.push((String::from("deltas"), JsonValue::Array(delta_items)));

        let removed_items = self
            .removed_files
            .iter()
            .map(|p| JsonValue::String(p.clone()))
            .collect();
        root.push((
            String::from("removed_files"),
            JsonValue::Array(removed_items),
        ));

        if let Some(min_launcher) = &self.min_launcher_version {
            root.push((
                String::from("min_launcher_version"),
                JsonValue::String(min_launcher.clone()),
            ));
        }

        if let Some(notes) = &self.release_notes
            && !notes.trim().is_empty()
        {
            root.push((
                String::from("release_notes"),
                JsonValue::String(notes.clone()),
            ));
        }

        if include_signature && let Some(sig) = &self.signature_ed25519_hex {
            root.push((
                String::from("signature_ed25519_hex"),
                JsonValue::String(sig.to_ascii_lowercase()),
            ));
        }

        JsonValue::Object(root)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAction {
    Skip {
        path: String,
        sha256: String,
        size: u64,
    },
    ApplyDelta {
        path: String,
        delta: DeltaPatch,
        fallback_full: ManifestFile,
    },
    DownloadFull {
        file: ManifestFile,
    },
    Remove {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanSummary {
    pub total_files: usize,
    pub skip_count: usize,
    pub delta_count: usize,
    pub download_full_count: usize,
    pub remove_count: usize,
    pub download_bytes: u64,
    pub skipped_bytes: u64,
    pub full_equivalent_bytes: u64,
    pub saved_bytes: u64,
    pub savings_ratio: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdatePlan {
    pub target_version: String,
    pub channel: String,
    pub platform: String,
    pub actions: Vec<PlanAction>,
    pub summary: PlanSummary,
}

pub fn plan_update(
    app_dir: &Path,
    manifest: &UpdateManifest,
    current_version: Option<&str>,
) -> UpdateResult<UpdatePlan> {
    manifest.validate()?;

    let normalized_current = current_version
        .and_then(|v| SemVer::parse(v).ok())
        .map(|v| v.to_version_string());

    let mut deltas_by_path: BTreeMap<&str, Vec<&DeltaPatch>> = BTreeMap::new();
    for delta in &manifest.deltas {
        deltas_by_path
            .entry(delta.target_path.as_str())
            .or_default()
            .push(delta);
    }

    let mut actions = Vec::with_capacity(manifest.files.len() + manifest.removed_files.len());
    let mut skip_count = 0usize;
    let mut delta_count = 0usize;
    let mut download_full_count = 0usize;
    let mut remove_count = 0usize;
    let mut download_bytes = 0u64;
    let mut skipped_bytes = 0u64;
    let mut full_equivalent_bytes = 0u64;

    for file in &manifest.files {
        full_equivalent_bytes = full_equivalent_bytes.saturating_add(file.archive_size);
        let safe_rel = sanitize_relative_path(Path::new(&file.path))
            .ok_or_else(|| UpdateError::UnsafePath(file.path.clone()))?;
        let local_path = app_dir.join(safe_rel);

        if local_path.is_file() {
            let local_sha = sha256_file(&local_path)?;
            if local_sha.eq_ignore_ascii_case(&file.sha256) {
                skip_count += 1;
                skipped_bytes = skipped_bytes.saturating_add(file.archive_size);
                actions.push(PlanAction::Skip {
                    path: file.path.clone(),
                    sha256: local_sha,
                    size: file.size,
                });
                continue;
            }

            let matched_delta = deltas_by_path
                .get(file.path.as_str())
                .into_iter()
                .flat_map(|candidates| candidates.iter().copied())
                .filter(|d| {
                    d.from_sha256.eq_ignore_ascii_case(&local_sha)
                        && d.target_sha256.eq_ignore_ascii_case(&file.sha256)
                })
                .min_by_key(|d| {
                    let version_rank = match &normalized_current {
                        Some(cur)
                            if SemVer::parse(&d.from_version)
                                .map(|v| v.to_version_string())
                                .ok()
                                .as_deref()
                                == Some(cur.as_str()) =>
                        {
                            0u8
                        }
                        _ => 1u8,
                    };
                    (version_rank, d.patch_size)
                })
                .cloned();

            if let Some(delta) = matched_delta {
                delta_count += 1;
                download_bytes = download_bytes.saturating_add(delta.patch_size);
                actions.push(PlanAction::ApplyDelta {
                    path: file.path.clone(),
                    delta,
                    fallback_full: file.clone(),
                });
            } else {
                download_full_count += 1;
                download_bytes = download_bytes.saturating_add(file.archive_size);
                actions.push(PlanAction::DownloadFull { file: file.clone() });
            }
        } else {
            download_full_count += 1;
            download_bytes = download_bytes.saturating_add(file.archive_size);
            actions.push(PlanAction::DownloadFull { file: file.clone() });
        }
    }

    for rem in &manifest.removed_files {
        let safe_rel = sanitize_relative_path(Path::new(rem))
            .ok_or_else(|| UpdateError::UnsafePath(rem.clone()))?;
        let local_path = app_dir.join(safe_rel);
        if fs::symlink_metadata(&local_path).is_ok() {
            remove_count += 1;
            actions.push(PlanAction::Remove { path: rem.clone() });
        }
    }

    let saved_bytes = full_equivalent_bytes.saturating_sub(download_bytes);
    let savings_ratio = if full_equivalent_bytes == 0 {
        0.0
    } else {
        saved_bytes as f64 / full_equivalent_bytes as f64
    };

    Ok(UpdatePlan {
        target_version: manifest.version.clone(),
        channel: manifest.channel.clone(),
        platform: manifest.platform.clone(),
        actions,
        summary: PlanSummary {
            total_files: manifest.files.len(),
            skip_count,
            delta_count,
            download_full_count,
            remove_count,
            download_bytes,
            skipped_bytes,
            full_equivalent_bytes,
            saved_bytes,
            savings_ratio,
        },
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeltaApplyReport {
    pub target_version: String,
    pub skipped_paths: Vec<String>,
    pub delta_applied_paths: Vec<String>,
    pub full_downloaded_paths: Vec<String>,
    pub fallback_to_full_paths: Vec<String>,
    pub removed_paths: Vec<String>,
    pub summary: PlanSummary,
}

pub fn apply_manifest_update<S: ReleaseSource>(
    source: &S,
    app_dir: &Path,
    manifest: &UpdateManifest,
    current_version: Option<&str>,
) -> UpdateResult<DeltaApplyReport> {
    let plan = plan_update(app_dir, manifest, current_version)?;
    fs::create_dir_all(app_dir)?;

    let seq = DELTA_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = app_dir.join(format!(".pengj-delta-stage-{}-{seq}", std::process::id()));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir)?;

    let result = execute_staged_plan(source, app_dir, &staging_dir, &plan);
    let _ = fs::remove_dir_all(&staging_dir);
    result
}

fn execute_staged_plan<S: ReleaseSource>(
    source: &S,
    app_dir: &Path,
    staging_dir: &Path,
    plan: &UpdatePlan,
) -> UpdateResult<DeltaApplyReport> {
    let mut skipped_paths = Vec::new();
    let mut delta_applied_paths = Vec::new();
    let mut full_downloaded_paths = Vec::new();
    let mut fallback_to_full_paths = Vec::new();
    let mut removed_rel_paths = Vec::new();

    let mut replacements = Vec::new();
    let mut removals = Vec::new();

    for (idx, action) in plan.actions.iter().enumerate() {
        match action {
            PlanAction::Skip { path, .. } => {
                skipped_paths.push(path.clone());
            }
            PlanAction::ApplyDelta {
                path,
                delta,
                fallback_full,
            } => {
                let safe_rel = sanitize_relative_path(Path::new(path))
                    .ok_or_else(|| UpdateError::UnsafePath(path.clone()))?;
                let local_dest = app_dir.join(&safe_rel);
                let delta_attempt =
                    try_reconstruct_via_delta(source, &local_dest, delta, fallback_full);
                let final_bytes = match delta_attempt {
                    Ok(bytes) => {
                        delta_applied_paths.push(path.clone());
                        bytes
                    }
                    Err(_) => {
                        let bytes = download_and_verify_full_file(source, fallback_full)?;
                        fallback_to_full_paths.push(path.clone());
                        bytes
                    }
                };
                let staged = staging_dir.join(format!("item-{idx}.bin"));
                fs::write(&staged, &final_bytes)?;
                replacements.push(FileReplacement {
                    staged,
                    dest: local_dest,
                    expected_sha256: Some(fallback_full.sha256.clone()),
                    executable: fallback_full.executable,
                });
            }
            PlanAction::DownloadFull { file } => {
                let safe_rel = sanitize_relative_path(Path::new(&file.path))
                    .ok_or_else(|| UpdateError::UnsafePath(file.path.clone()))?;
                let bytes = download_and_verify_full_file(source, file)?;
                let staged = staging_dir.join(format!("item-{idx}.bin"));
                fs::write(&staged, &bytes)?;
                replacements.push(FileReplacement {
                    staged,
                    dest: app_dir.join(safe_rel),
                    expected_sha256: Some(file.sha256.clone()),
                    executable: file.executable,
                });
                full_downloaded_paths.push(file.path.clone());
            }
            PlanAction::Remove { path } => {
                let safe_rel = sanitize_relative_path(Path::new(path))
                    .ok_or_else(|| UpdateError::UnsafePath(path.clone()))?;
                removals.push(app_dir.join(safe_rel));
                removed_rel_paths.push(path.clone());
            }
        }
    }

    let _tx = apply_file_transaction(&replacements, &removals)?;

    Ok(DeltaApplyReport {
        target_version: plan.target_version.clone(),
        skipped_paths,
        delta_applied_paths,
        full_downloaded_paths,
        fallback_to_full_paths,
        removed_paths: removed_rel_paths,
        summary: plan.summary.clone(),
    })
}

fn read_regular_file_bounded(path: &Path, max_bytes: usize, label: &str) -> UpdateResult<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(UpdateError::UnsafePath(format!(
            "refusing to read symlink or non-regular {label}: `{}`",
            path.display()
        )));
    }
    let file_len = meta.len();
    if file_len > max_bytes as u64 {
        return Err(UpdateError::InvalidManifest(format!(
            "{label} `{}` size {file_len} exceeds maximum allowed {max_bytes} bytes",
            path.display()
        )));
    }
    let file = File::open(path)?;
    let initial_cap = usize::try_from(file_len)
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(initial_cap);
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(UpdateError::InvalidManifest(format!(
            "{label} `{}` grew beyond maximum allowed {max_bytes} bytes while reading",
            path.display()
        )));
    }
    Ok(buf)
}

fn try_reconstruct_via_delta<S: ReleaseSource>(
    source: &S,
    local_path: &Path,
    delta: &DeltaPatch,
    target: &ManifestFile,
) -> UpdateResult<Vec<u8>> {
    if delta.algorithm != DELTA_ALGORITHM_V1 {
        return Err(UpdateError::Delta(format!(
            "unsupported delta algorithm `{}`",
            delta.algorithm
        )));
    }
    let old_bytes =
        read_regular_file_bounded(local_path, DEFAULT_MAX_OUTPUT_BYTES, "local baseline file")?;
    ChecksumVerifier::verify_bytes(&delta.target_path, &old_bytes, &delta.from_sha256)?;
    let patch_bytes = source.download_bytes(&delta.patch_url)?;
    ChecksumVerifier::verify_bytes(&delta.patch_url, &patch_bytes, &delta.patch_sha256)?;
    let reconstructed = apply_delta(&old_bytes, &patch_bytes)?;
    ChecksumVerifier::verify_bytes(&target.path, &reconstructed, &target.sha256)?;
    Ok(reconstructed)
}

fn download_and_verify_full_file<S: ReleaseSource>(
    source: &S,
    file: &ManifestFile,
) -> UpdateResult<Vec<u8>> {
    let archive_bytes = source.download_bytes(&file.archive_url)?;
    ChecksumVerifier::verify_bytes(&file.archive_url, &archive_bytes, &file.archive_sha256)?;
    let raw_bytes = match file.compression.as_str() {
        "none" => archive_bytes,
        "lz" => decompress_bytes(&archive_bytes, DEFAULT_MAX_OUTPUT_BYTES)?,
        other => {
            return Err(UpdateError::Extract(format!(
                "unsupported single-file compression `{other}` for `{}`",
                file.path
            )));
        }
    };
    ChecksumVerifier::verify_bytes(&file.path, &raw_bytes, &file.sha256)?;
    Ok(raw_bytes)
}

#[derive(Debug, Clone)]
pub struct PackManifestOptions {
    pub root_dir: PathBuf,
    pub version: String,
    pub channel: String,
    pub platform: String,
    pub asset_base_url: String,
    pub published_at: Option<String>,
    pub immutable_components: Vec<String>,
    pub delta_targets: Vec<String>,
    pub prev_manifests: Vec<PathBuf>,
    pub prev_dirs: Vec<PathBuf>,
    pub patch_threshold: f64,
    pub compression: String,
    pub full_package: Option<FullPackage>,
    pub min_launcher_version: Option<String>,
    pub release_notes: Option<String>,
    pub out_dir: PathBuf,
    pub out_manifest: PathBuf,
}

impl Default for PackManifestOptions {
    fn default() -> Self {
        Self {
            root_dir: PathBuf::new(),
            version: String::new(),
            channel: String::from("stable"),
            platform: String::new(),
            asset_base_url: String::new(),
            published_at: None,
            immutable_components: Vec::new(),
            delta_targets: Vec::new(),
            prev_manifests: Vec::new(),
            prev_dirs: Vec::new(),
            patch_threshold: DEFAULT_PATCH_THRESHOLD,
            compression: String::from("none"),
            full_package: None,
            min_launcher_version: None,
            release_notes: None,
            out_dir: PathBuf::new(),
            out_manifest: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PackManifestReport {
    pub manifest: UpdateManifest,
    pub manifest_path: PathBuf,
    pub reused_files: usize,
    pub emitted_files: usize,
    pub emitted_deltas: usize,
    pub omitted_deltas: usize,
    pub removed_files: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackCompression {
    None,
    Lz,
}

pub fn pack_manifest(opts: &PackManifestOptions) -> UpdateResult<PackManifestReport> {
    SemVer::parse(&opts.version)?;
    if !opts.root_dir.is_dir() {
        return Err(UpdateError::InvalidManifest(format!(
            "root directory does not exist: `{}`",
            opts.root_dir.display()
        )));
    }
    if opts.asset_base_url.trim().is_empty() {
        return Err(UpdateError::InvalidManifest(String::from(
            "asset_base_url must not be empty",
        )));
    }
    let pack_compression = match opts.compression.as_str() {
        "none" => PackCompression::None,
        "lz" => PackCompression::Lz,
        other => {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported compression `{other}` (expected `none` or `lz`)"
            )));
        }
    };

    fs::create_dir_all(&opts.out_dir)?;
    if let Some(parent) = opts.out_manifest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut prev_manifests = Vec::with_capacity(opts.prev_manifests.len());
    for path in &opts.prev_manifests {
        let raw_bytes =
            read_regular_file_bounded(path, MAX_MANIFEST_JSON_BYTES, "previous manifest")?;
        let raw = String::from_utf8(raw_bytes).map_err(|err| {
            UpdateError::InvalidManifest(format!(
                "previous manifest `{}` is not valid UTF-8: {err}",
                path.display()
            ))
        })?;
        let parsed = UpdateManifest::from_json(&raw)?;
        prev_manifests.push(parsed);
    }
    prev_manifests.sort_by(|a, b| {
        let va = SemVer::parse(&a.version).ok();
        let vb = SemVer::parse(&b.version).ok();
        vb.cmp(&va)
    });

    let mut reusable_by_path: BTreeMap<&str, Vec<&ManifestFile>> = BTreeMap::new();
    for hist in &prev_manifests {
        for f in &hist.files {
            reusable_by_path.entry(f.path.as_str()).or_default().push(f);
        }
    }

    let mut prev_file_index: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
    for dir in &opts.prev_dirs {
        if !dir.is_dir() {
            continue;
        }
        for (rel, full_path) in collect_files_sorted(dir)? {
            let digest = sha256_file(&full_path)?;
            let bucket = prev_file_index.entry(rel).or_default();
            if !bucket.iter().any(|(existing, _)| existing == &digest) {
                bucket.push((digest, full_path));
            }
        }
    }

    let immutable_set: BTreeSet<&str> = opts
        .immutable_components
        .iter()
        .map(String::as_str)
        .collect();
    let delta_target_set: BTreeSet<&str> = opts.delta_targets.iter().map(String::as_str).collect();
    let base_url = opts.asset_base_url.trim_end_matches('/');

    let current_files = collect_files_sorted(&opts.root_dir)?;
    let mut current_paths = BTreeSet::new();
    let mut component_ids = BTreeSet::new();
    let mut files = Vec::with_capacity(current_files.len());
    let mut deltas = Vec::new();

    let mut reused_files = 0usize;
    let mut emitted_files = 0usize;
    let mut emitted_deltas = 0usize;
    let mut omitted_deltas = 0usize;

    for (rel_path, full_path) in &current_files {
        current_paths.insert(rel_path.clone());
        let component = infer_component(rel_path);
        component_ids.insert(component.clone());

        let raw_bytes =
            read_regular_file_bounded(full_path, DEFAULT_MAX_OUTPUT_BYTES, "package source file")?;
        let sha256 = sha256_hex(&raw_bytes);
        let size = raw_bytes.len() as u64;
        let executable = is_executable_file(full_path);

        let is_immutable =
            immutable_set.contains(component.as_str()) || immutable_set.contains(rel_path.as_str());

        let reused_prev = if is_immutable {
            reusable_by_path.get(rel_path.as_str()).and_then(|entries| {
                entries.iter().copied().find(|prev| {
                    prev.compression == opts.compression
                        && prev.sha256.eq_ignore_ascii_case(&sha256)
                })
            })
        } else {
            None
        };

        let (archive_url, archive_sha256, archive_size, compression, reused) =
            if let Some(prev) = reused_prev {
                reused_files += 1;
                (
                    prev.archive_url.clone(),
                    prev.archive_sha256.clone(),
                    prev.archive_size,
                    prev.compression.clone(),
                    true,
                )
            } else {
                let (archive_sha, archive_sz) = match pack_compression {
                    PackCompression::None => {
                        let asset_name = make_file_asset_name(rel_path, &sha256, &opts.compression);
                        fs::write(opts.out_dir.join(&asset_name), &raw_bytes)?;
                        (sha256.clone(), size)
                    }
                    PackCompression::Lz => {
                        let archive_bytes = compress_bytes(&raw_bytes);
                        let archive_sha = sha256_hex(&archive_bytes);
                        let archive_sz = archive_bytes.len() as u64;
                        let asset_name =
                            make_file_asset_name(rel_path, &archive_sha, &opts.compression);
                        fs::write(opts.out_dir.join(&asset_name), &archive_bytes)?;
                        (archive_sha, archive_sz)
                    }
                };
                let asset_name = make_file_asset_name(rel_path, &archive_sha, &opts.compression);
                emitted_files += 1;
                (
                    format!("{base_url}/{asset_name}"),
                    archive_sha,
                    archive_sz,
                    opts.compression.clone(),
                    false,
                )
            };

        files.push(ManifestFile {
            path: rel_path.clone(),
            sha256: sha256.clone(),
            size,
            executable,
            component: component.clone(),
            archive_url,
            archive_sha256,
            archive_size,
            compression,
        });

        let delta_eligible = if delta_target_set.is_empty() {
            !reused && !is_immutable
        } else {
            delta_target_set.contains(rel_path.as_str())
                || delta_target_set.contains(component.as_str())
        };
        if !delta_eligible {
            continue;
        }

        let mut seen_from_hashes = BTreeSet::new();
        for hist in &prev_manifests {
            let Some(prev_file) = hist.files.iter().find(|f| f.path == *rel_path) else {
                continue;
            };
            let from_sha = prev_file.sha256.to_ascii_lowercase();
            if from_sha == sha256 || !seen_from_hashes.insert(from_sha.clone()) {
                continue;
            }
            let Some(old_path) = prev_file_index
                .get(rel_path.as_str())
                .and_then(|bucket| bucket.iter().find(|(d, _)| d == &from_sha))
                .map(|(_, path)| path)
            else {
                continue;
            };
            let old_bytes =
                read_regular_file_bounded(old_path, DEFAULT_MAX_OUTPUT_BYTES, "baseline file")?;
            match generate_delta_with_threshold(
                &old_bytes,
                &raw_bytes,
                archive_size,
                opts.patch_threshold,
            )? {
                Some(patch_bytes) => {
                    let patch_sha = sha256_hex(&patch_bytes);
                    let patch_size = patch_bytes.len() as u64;
                    let patch_name = make_delta_asset_name(rel_path, &from_sha, &sha256);
                    fs::write(opts.out_dir.join(&patch_name), &patch_bytes)?;
                    deltas.push(DeltaPatch {
                        target_path: rel_path.clone(),
                        from_version: hist.version.clone(),
                        from_sha256: from_sha,
                        target_sha256: sha256.clone(),
                        algorithm: String::from(DELTA_ALGORITHM_V1),
                        patch_url: format!("{base_url}/{patch_name}"),
                        patch_sha256: patch_sha,
                        patch_size,
                    });
                    emitted_deltas += 1;
                }
                None => {
                    omitted_deltas += 1;
                }
            }
        }
    }

    let mut removed_files = Vec::new();
    if let Some(latest_prev) = prev_manifests.first() {
        for prev_file in &latest_prev.files {
            if !current_paths.contains(&prev_file.path) {
                removed_files.push(prev_file.path.clone());
            }
        }
        removed_files.sort();
    }

    let components: Vec<ComponentSpec> = component_ids
        .into_iter()
        .map(|id| ComponentSpec {
            immutable: immutable_set.contains(id.as_str()),
            id,
        })
        .collect();

    let published_at = opts
        .published_at
        .clone()
        .unwrap_or_else(current_utc_rfc3339);

    let manifest = UpdateManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        version: opts.version.clone(),
        channel: opts.channel.clone(),
        platform: opts.platform.clone(),
        published_at,
        full_package: opts.full_package.clone(),
        components,
        files,
        deltas,
        removed_files: removed_files.clone(),
        min_launcher_version: opts.min_launcher_version.clone(),
        release_notes: opts
            .release_notes
            .clone()
            .filter(|notes| !notes.trim().is_empty()),
        signature_ed25519_hex: None,
    };
    manifest.validate()?;

    fs::write(&opts.out_manifest, manifest.to_json_pretty())?;

    Ok(PackManifestReport {
        manifest,
        manifest_path: opts.out_manifest.clone(),
        reused_files,
        emitted_files,
        emitted_deltas,
        omitted_deltas,
        removed_files: removed_files.len(),
    })
}

pub fn verify_manifest_assets(manifest: &UpdateManifest, assets_dir: &Path) -> UpdateResult<usize> {
    manifest.validate()?;
    let mut verified = 0usize;

    for file in &manifest.files {
        if let Some(asset_name) = extract_url_basename(&file.archive_url) {
            let candidate = assets_dir.join(asset_name);
            if verify_single_asset_streaming(
                &candidate,
                asset_name,
                file.archive_size,
                &file.archive_sha256,
                "asset",
            )? {
                verified += 1;
            }
        }
    }

    for delta in &manifest.deltas {
        if let Some(asset_name) = extract_url_basename(&delta.patch_url) {
            let candidate = assets_dir.join(asset_name);
            if verify_single_asset_streaming(
                &candidate,
                asset_name,
                delta.patch_size,
                &delta.patch_sha256,
                "patch",
            )? {
                verified += 1;
            }
        }
    }

    Ok(verified)
}

fn verify_single_asset_streaming(
    candidate: &Path,
    asset_name: &str,
    expected_size: u64,
    expected_sha256: &str,
    kind_label: &str,
) -> UpdateResult<bool> {
    let meta = match fs::symlink_metadata(candidate) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        return Err(UpdateError::UnsafePath(format!(
            "refusing to verify symlink {kind_label} `{asset_name}`"
        )));
    }
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let (actual_sha, actual_len) = sha256_file_and_len(candidate)?;
    if actual_len != expected_size {
        return Err(UpdateError::InvalidManifest(format!(
            "{kind_label} size mismatch for `{asset_name}`: expected {expected_size}, actual {actual_len}"
        )));
    }
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if actual_sha != expected {
        return Err(UpdateError::ChecksumMismatch {
            asset: asset_name.to_string(),
            expected,
            actual: actual_sha,
        });
    }
    Ok(true)
}

fn validate_manifest_path(raw: &str) -> UpdateResult<String> {
    if !is_safe_relative_path(raw) {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    }
    let Some(sanitized) = sanitize_relative_path(Path::new(raw)) else {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    };
    let mut parts = Vec::new();
    for comp in sanitized.components() {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    Ok(parts.join("/"))
}

fn validate_sha256_hex(label: &str, raw: &str) -> UpdateResult<()> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(UpdateError::InvalidManifest(format!(
            "invalid SHA-256 hex digest for `{label}`"
        )))
    }
}

fn required_string(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<String> {
    map.get(key)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("missing field `{key}`")))?
        .as_str()
        .map(str::to_string)
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn optional_string(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<Option<String>> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

fn required_u64(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<u64> {
    map.get(key)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("missing field `{key}`")))?
        .as_u64()
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn required_bool(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<bool> {
    map.get(key)
        .ok_or_else(|| UpdateError::InvalidManifest(format!("missing field `{key}`")))?
        .as_bool()
        .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}")))
}

fn optional_bool(map: &BTreeMap<String, &JsonValue>, key: &str) -> UpdateResult<Option<bool>> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .map_err(|e| UpdateError::InvalidManifest(format!("field `{key}`: {e}"))),
    }
}

fn collect_files_sorted(root: &Path) -> UpdateResult<Vec<(String, PathBuf)>> {
    let mut results = Vec::new();
    walk_dir(root, root, &mut results)?;
    results.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(results)
}

fn walk_dir(root: &Path, current: &Path, out: &mut Vec<(String, PathBuf)>) -> UpdateResult<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk_dir(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|err| UpdateError::InvalidManifest(err.to_string()))?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_str, path));
        }
    }
    Ok(())
}

fn infer_component(rel_path: &str) -> String {
    match rel_path.split_once('/') {
        Some((top, _)) if !top.is_empty() => top.to_string(),
        _ => String::from("app"),
    }
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("bat"))
    }
}

fn sanitize_asset_stem(rel_path: &str) -> String {
    rel_path
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn make_file_asset_name(rel_path: &str, sha256: &str, compression: &str) -> String {
    let stem = sanitize_asset_stem(rel_path);
    let short_hash = &sha256[..12.min(sha256.len())];
    match compression {
        "lz" => format!("file-{stem}-{short_hash}.pjlz"),
        _ => format!("file-{stem}-{short_hash}.bin"),
    }
}

fn make_delta_asset_name(rel_path: &str, from_sha: &str, target_sha: &str) -> String {
    let stem = sanitize_asset_stem(rel_path);
    let f = &from_sha[..8.min(from_sha.len())];
    let t = &target_sha[..8.min(target_sha.len())];
    format!("delta-{stem}-{f}-to-{t}.pjdelta")
}

fn extract_url_basename(url: &str) -> Option<&str> {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let name = clean.rsplit('/').next()?;
    if name.is_empty() || name.contains('\\') || !is_safe_relative_path(name) {
        None
    } else {
        Some(name)
    }
}

#[must_use]
pub fn current_utc_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SAMPLE_SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SAMPLE_SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn sample_file(path: &str) -> ManifestFile {
        ManifestFile {
            path: path.to_string(),
            sha256: String::from(SAMPLE_SHA_A),
            size: 1024,
            executable: false,
            component: String::from("app"),
            archive_url: format!("https://example.invalid/assets/{path}.bin"),
            archive_sha256: String::from(SAMPLE_SHA_A),
            archive_size: 1024,
            compression: String::from("none"),
        }
    }

    fn sample_delta(target_path: &str, idx: usize) -> DeltaPatch {
        DeltaPatch {
            target_path: target_path.to_string(),
            from_version: format!("0.1.{idx}"),
            from_sha256: String::from(SAMPLE_SHA_B),
            target_sha256: String::from(SAMPLE_SHA_A),
            algorithm: String::from(DELTA_ALGORITHM_V1),
            patch_url: format!("https://example.invalid/deltas/patch-{idx}.pjdelta"),
            patch_sha256: String::from(SAMPLE_SHA_C),
            patch_size: 128,
        }
    }

    fn sample_manifest(files: Vec<ManifestFile>, deltas: Vec<DeltaPatch>) -> UpdateManifest {
        UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("1.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x64"),
            published_at: String::from("2026-12-24T00:00:00Z"),
            full_package: None,
            components: Vec::new(),
            files,
            deltas,
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        }
    }

    #[test]
    fn from_json_rejects_excessive_files_array_before_entry_deserialization() {
        let mut json = String::from(
            r#"{"schema_version":1,"version":"1.0.0","channel":"stable","platform":"linux-x64","published_at":"2026-12-24T00:00:00Z","files":["#,
        );
        for i in 0..=MAX_MANIFEST_FILES {
            if i > 0 {
                json.push(',');
            }
            json.push_str("{}");
        }
        json.push_str("]}");
        assert!(json.len() < MAX_MANIFEST_JSON_BYTES);

        let err = UpdateManifest::from_json(&json)
            .expect_err("must reject files array exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest files count")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn from_json_rejects_oversized_raw_json_before_parsing() {
        let oversized = " ".repeat(MAX_MANIFEST_JSON_BYTES + 1);
        let err = UpdateManifest::from_json(&oversized)
            .expect_err("must reject raw JSON exceeding MAX_MANIFEST_JSON_BYTES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest JSON size")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn validate_enforces_max_manifest_files_removed_files_and_components() {
        let exact_files: Vec<ManifestFile> = (0..MAX_MANIFEST_FILES)
            .map(|i| sample_file(&format!("assets/file-{i}.bin")))
            .collect();
        let valid_manifest = sample_manifest(exact_files, Vec::new());
        valid_manifest
            .validate()
            .expect("manifest at exact MAX_MANIFEST_FILES limit must pass");

        let mut too_many_files = valid_manifest;
        too_many_files
            .files
            .push(sample_file("assets/file-overflow.bin"));
        let err = too_many_files
            .validate()
            .expect_err("must reject files exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest files count")),
            "unexpected error: {err:?}"
        );

        let mut too_many_removed = sample_manifest(vec![sample_file("app/main.bin")], Vec::new());
        too_many_removed.removed_files = (0..=MAX_MANIFEST_FILES)
            .map(|i| format!("legacy/old-{i}.bin"))
            .collect();
        let err = too_many_removed
            .validate()
            .expect_err("must reject removed_files exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest removed_files count")),
            "unexpected error: {err:?}"
        );

        let mut too_many_components =
            sample_manifest(vec![sample_file("app/main.bin")], Vec::new());
        too_many_components.components = (0..=MAX_MANIFEST_FILES)
            .map(|i| ComponentSpec {
                id: format!("comp-{i}"),
                immutable: false,
            })
            .collect();
        let err = too_many_components
            .validate()
            .expect_err("must reject components exceeding MAX_MANIFEST_FILES");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("manifest components count")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn validate_and_from_json_enforce_max_deltas_per_file() {
        let exact_deltas: Vec<DeltaPatch> = (0..MAX_DELTAS_PER_FILE)
            .map(|i| sample_delta("bin/app", i))
            .collect();
        let valid_manifest = sample_manifest(vec![sample_file("bin/app")], exact_deltas);
        valid_manifest
            .validate()
            .expect("exact MAX_DELTAS_PER_FILE must pass");
        let reparsed = UpdateManifest::from_json(&valid_manifest.to_json_pretty())
            .expect("from_json at exact MAX_DELTAS_PER_FILE must pass");
        assert_eq!(reparsed.deltas.len(), MAX_DELTAS_PER_FILE);

        let mut single_file_overflow = valid_manifest;
        single_file_overflow
            .deltas
            .push(sample_delta("bin/app", MAX_DELTAS_PER_FILE));
        let err = single_file_overflow
            .validate()
            .expect_err("must reject single-file delta overflow");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("exceeds safety limit")),
            "unexpected error: {err:?}"
        );
        let err = UpdateManifest::from_json(&single_file_overflow.to_json_pretty())
            .expect_err("from_json must reject single-file delta overflow");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("exceeds safety limit")),
            "unexpected error: {err:?}"
        );

        let skewed_deltas: Vec<DeltaPatch> = (0..=MAX_DELTAS_PER_FILE)
            .map(|i| sample_delta("bin/app", i))
            .collect();
        let skewed_manifest = sample_manifest(
            vec![sample_file("bin/app"), sample_file("bin/helper")],
            skewed_deltas,
        );
        let err = skewed_manifest
            .validate()
            .expect_err("must reject per-file delta overflow in multi-file manifest");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("delta count for `bin/app` exceeds safety limit")),
            "unexpected error: {err:?}"
        );
        let err = UpdateManifest::from_json(&skewed_manifest.to_json_pretty())
            .expect_err("from_json must reject per-file delta overflow in multi-file manifest");
        assert!(
            matches!(&err, UpdateError::InvalidManifest(msg) if msg.contains("delta count for `bin/app` exceeds safety limit")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn extract_url_basename_rejects_traversal_and_reserved_names() {
        assert_eq!(
            extract_url_basename("https://example.com/releases/app.bin?sig=abc#top"),
            Some("app.bin")
        );
        assert_eq!(extract_url_basename("https://example.com/.."), None);
        assert_eq!(extract_url_basename("https://example.com/CON.txt"), None);
        assert_eq!(
            extract_url_basename("https://example.com/sub\\..\\evil"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_manifest_assets_uses_streaming_check_and_rejects_symlink_asset() {
        use std::os::unix::fs::symlink;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "unbound_manifest_verify_stream_{}_{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let payload = b"streaming-verified-asset-payload";
        let digest = sha256_hex(payload);
        let asset_name = "app-v1.bin";
        let asset_path = root.join(asset_name);
        fs::write(&asset_path, payload).unwrap();

        let manifest = UpdateManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            version: String::from("1.0.0"),
            channel: String::from("stable"),
            platform: String::from("linux-x64"),
            published_at: String::from("2026-12-24T00:00:00Z"),
            full_package: None,
            components: vec![ComponentSpec {
                id: String::from("bin"),
                immutable: false,
            }],
            files: vec![ManifestFile {
                path: String::from("bin/app"),
                sha256: digest.clone(),
                size: payload.len() as u64,
                executable: true,
                component: String::from("bin"),
                archive_url: format!("https://example.com/{asset_name}"),
                archive_sha256: digest,
                archive_size: payload.len() as u64,
                compression: String::from("none"),
            }],
            deltas: Vec::new(),
            removed_files: Vec::new(),
            min_launcher_version: None,
            release_notes: None,
            signature_ed25519_hex: None,
        };

        assert_eq!(verify_manifest_assets(&manifest, &root).unwrap(), 1);

        let outside = root.join("outside.bin");
        fs::write(&outside, payload).unwrap();
        fs::remove_file(&asset_path).unwrap();
        symlink(&outside, &asset_path).unwrap();

        let err = verify_manifest_assets(&manifest, &root).unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath for symlink asset, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
