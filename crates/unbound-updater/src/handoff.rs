use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use unbound_updater_core::{cleanup_rollback_backups, cleanup_stale_backup_dirs};

use crate::error::{UpdaterError, UpdaterResult};
use crate::network::profile::write_file_atomic_private;

pub const PENDING_HANDOFF_FILE_NAME: &str = "pending-update.json";
pub const STAGED_MANIFEST_FILE_NAME: &str = "manifest.json";
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 10 * 60 * 1000;
pub const DEFAULT_HANDOFF_TTL_SECS: u64 = 7 * 24 * 60 * 60;
pub const MAX_HANDOFF_TTL_SECS: u64 = 30 * 24 * 60 * 60;
pub const MAX_PENDING_HANDOFF_BYTES: usize = 64 * 1024;
pub const MAX_STAGED_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_HANDOFF_VERSION_LEN: usize = 128;
pub const MAX_HANDOFF_PATH_LEN: usize = 4096;
pub const LEGACY_CLEANUP_MAX_DEPTH: usize = 8;
pub const LEGACY_CLEANUP_MAX_ENTRIES: usize = 4096;
pub const DEFAULT_UPDATER_LOG_FILE_NAME: &str = "updater.log";
pub const PORTABLE_MARKER_FILE_NAME: &str = ".portable";
pub const ROLLBACK_BACKUP_DIR_NAME: &str = "rollback";
pub const LEGACY_TMP_DIR_NAME: &str = "tmp";
pub const LEGACY_RUNNER_PREFIX: &str = "runner-";
pub const WINDOWS_ELEVATED_SHOW_CMD: i32 = 1;
pub const HANDOFF_SCHEMA_VERSION: u32 = 1;

static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallCapability {
    WritableUserOrPortable,
    RequiresElevationUac,
    ManagedReadOnly,
}

impl InstallCapability {
    #[must_use]
    pub const fn allows_in_place_update(self) -> bool {
        !matches!(self, Self::ManagedReadOnly)
    }

    #[must_use]
    pub const fn requires_elevation(self) -> bool {
        matches!(self, Self::RequiresElevationUac)
    }
}

#[must_use]
pub fn detect_install_capability(target_dir: &Path) -> InstallCapability {
    let is_writable = probe_directory_writable(target_dir);
    classify_install_capability(target_dir, is_writable, cfg!(windows))
}

#[must_use]
pub fn classify_install_capability(
    target_dir: &Path,
    is_writable: bool,
    is_windows: bool,
) -> InstallCapability {
    if !is_windows && is_unix_managed_readonly_path(target_dir) {
        return InstallCapability::ManagedReadOnly;
    }
    if is_writable {
        return InstallCapability::WritableUserOrPortable;
    }
    if is_windows {
        InstallCapability::RequiresElevationUac
    } else {
        InstallCapability::ManagedReadOnly
    }
}

fn is_unix_managed_readonly_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let managed_prefixes = [
        "/usr/",
        "/usr",
        "/opt/",
        "/snap/",
        "/app/",
        "/nix/store/",
        "/var/lib/flatpak/",
    ];
    managed_prefixes
        .iter()
        .any(|prefix| raw.as_ref() == *prefix || raw.starts_with(prefix))
}

fn probe_directory_writable(dir: &Path) -> bool {
    if !dir.exists() || !dir.is_dir() {
        return false;
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".unbound-updater-write-probe-{}-{seq}.tmp",
        std::process::id()
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn resolve_handoff_capability(
    handoff: &PendingUpdateHandoff,
    known_capability: Option<InstallCapability>,
) -> InstallCapability {
    if let Some(cap) = known_capability {
        return cap;
    }
    if !cfg!(windows) && is_unix_managed_readonly_path(&handoff.target_dir) {
        return InstallCapability::ManagedReadOnly;
    }
    if handoff.requires_elevation {
        InstallCapability::RequiresElevationUac
    } else {
        InstallCapability::WritableUserOrPortable
    }
}

fn validate_path_syntax(
    field_name: &str,
    path: &Path,
    require_absolute: bool,
) -> UpdaterResult<()> {
    if path.as_os_str().is_empty() {
        return Err(UpdaterError::Handoff(format!(
            "handoff field `{field_name}` must not be empty"
        )));
    }
    if path.as_os_str().len() > MAX_HANDOFF_PATH_LEN {
        return Err(UpdaterError::Handoff(format!(
            "handoff field `{field_name}` exceeds maximum path length ({MAX_HANDOFF_PATH_LEN} bytes)"
        )));
    }
    let lossy = path.to_string_lossy();
    if lossy.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(UpdaterError::Handoff(format!(
            "handoff field `{field_name}` contains NUL or control characters"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(UpdaterError::Handoff(format!(
            "handoff field `{field_name}` must not contain parent directory traversal (`..`)"
        )));
    }
    if require_absolute && !path.is_absolute() {
        return Err(UpdaterError::Handoff(format!(
            "handoff field `{field_name}` must be an absolute path: `{}`",
            path.display()
        )));
    }
    Ok(())
}

fn validate_target_version(version: &str) -> UpdaterResult<()> {
    let trimmed = version.trim();
    if trimmed.is_empty() || trimmed != version {
        return Err(UpdaterError::Handoff(String::from(
            "handoff target_version must be non-empty without surrounding whitespace",
        )));
    }
    if version.len() > MAX_HANDOFF_VERSION_LEN {
        return Err(UpdaterError::Handoff(format!(
            "handoff target_version exceeds maximum length ({MAX_HANDOFF_VERSION_LEN} bytes)"
        )));
    }
    if version.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(UpdaterError::Handoff(String::from(
            "handoff target_version contains NUL or control characters",
        )));
    }
    if version.contains('/') || version.contains('\\') || version.contains("..") {
        return Err(UpdaterError::Handoff(format!(
            "handoff target_version contains unsafe path characters: `{version}`"
        )));
    }
    Ok(())
}

fn write_file_atomic_no_follow(path: &Path, content: &[u8], max_bytes: usize) -> UpdaterResult<()> {
    validate_path_syntax("output_path", path, false)?;
    if content.len() > max_bytes {
        return Err(UpdaterError::Handoff(format!(
            "serialized handoff payload for `{}` exceeds maximum size ({} > {max_bytes} bytes)",
            path.display(),
            content.len()
        )));
    }
    let parent = path.parent().ok_or_else(|| {
        UpdaterError::Handoff(format!(
            "cannot resolve parent directory for `{}`",
            path.display()
        ))
    })?;
    if !parent.as_os_str().is_empty() {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(UpdaterError::Handoff(format!(
                        "refusing to write through symlink directory `{}`",
                        parent.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(UpdaterError::Handoff(format!(
                        "handoff parent path is not a directory: `{}`",
                        parent.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(UpdaterError::Io(err)),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(UpdaterError::Handoff(format!(
                    "refusing to overwrite symlink `{}`",
                    path.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(UpdaterError::Handoff(format!(
                    "refusing to overwrite non-regular file `{}`",
                    path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(UpdaterError::Io(err)),
    }
    write_file_atomic_private(path, content)
}

fn read_bounded_regular_file_utf8(path: &Path, max_bytes: usize) -> UpdaterResult<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(UpdaterError::Io(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(UpdaterError::Handoff(format!(
            "refusing to read symlink handoff file `{}`",
            path.display()
        )));
    }
    if !meta.file_type().is_file() {
        return Err(UpdaterError::Handoff(format!(
            "handoff state path is not a regular file: `{}`",
            path.display()
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(UpdaterError::Handoff(format!(
            "handoff state file `{}` exceeds maximum allowed size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        )));
    }

    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(UpdaterError::Io(err)),
    };
    let open_meta = file.metadata()?;
    if !open_meta.file_type().is_file() {
        return Err(UpdaterError::Handoff(format!(
            "opened handoff state path is not a regular file: `{}`",
            path.display()
        )));
    }

    let initial_cap = usize::try_from(meta.len())
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(initial_cap);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(UpdaterError::Handoff(format!(
            "handoff state file `{}` exceeded maximum allowed size ({max_bytes} bytes)",
            path.display()
        )));
    }

    String::from_utf8(buf).map(Some).map_err(|err| {
        UpdaterError::Handoff(format!(
            "handoff state file `{}` is not valid UTF-8: {err}",
            path.display()
        ))
    })
}

#[must_use]
pub fn build_rollback_backup_dir(
    updates_dir: &Path,
    target_version: &str,
    timestamp_unix_secs: u64,
) -> PathBuf {
    let sanitized: String = target_version
        .trim()
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let version_segment = sanitized.trim_matches(|c| matches!(c, '.' | '_'));
    let version_label = if version_segment.is_empty() || version_segment.contains("..") {
        "unknown"
    } else {
        version_segment
    };
    updates_dir
        .join(ROLLBACK_BACKUP_DIR_NAME)
        .join(format!("{version_label}-{timestamp_unix_secs}"))
}

fn remove_dir_bounded_no_follow(root: &Path, max_depth: usize, max_entries: usize) -> bool {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return false;
    };
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return false;
    }

    let mut stack: Vec<(PathBuf, usize, bool)> = vec![(root.to_path_buf(), 0, false)];
    let mut visited = 0usize;
    let mut all_ok = true;

    while let Some((dir, depth, expanded)) = stack.pop() {
        if expanded {
            if fs::remove_dir(&dir).is_err() {
                all_ok = false;
            }
            continue;
        }
        if depth > max_depth {
            return false;
        }

        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        stack.push((dir, depth, true));

        for entry in entries {
            visited += 1;
            if visited > max_entries {
                return false;
            }
            let Ok(entry) = entry else {
                all_ok = false;
                continue;
            };
            let child_path = entry.path();
            let Ok(ft) = entry
                .file_type()
                .or_else(|_| fs::symlink_metadata(&child_path).map(|m| m.file_type()))
            else {
                all_ok = false;
                continue;
            };

            if ft.is_symlink() || ft.is_file() {
                if fs::remove_file(&child_path).is_err() {
                    all_ok = false;
                }
            } else if ft.is_dir() {
                if depth >= max_depth {
                    return false;
                }
                stack.push((child_path, depth + 1, false));
            } else if fs::remove_file(&child_path).is_err() {
                all_ok = false;
            }
        }
    }

    all_ok
}

#[must_use]
pub fn cleanup_legacy_updater_artifacts(
    updates_dir: &Path,
    target_dir: Option<&Path>,
    keep_backup_dir: Option<&Path>,
) -> usize {
    let mut cleaned = 0usize;

    let updates_is_real_dir = fs::symlink_metadata(updates_dir)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir());
    if !updates_is_real_dir {
        return 0;
    }

    let legacy_tmp_dir = updates_dir.join(LEGACY_TMP_DIR_NAME);
    let legacy_tmp_is_real_dir = fs::symlink_metadata(&legacy_tmp_dir)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir());
    if legacy_tmp_is_real_dir && let Ok(entries) = fs::read_dir(&legacy_tmp_dir) {
        for entry in entries.flatten().take(LEGACY_CLEANUP_MAX_ENTRIES) {
            let path = entry.path();
            let is_legacy_runner = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(LEGACY_RUNNER_PREFIX));
            if !is_legacy_runner {
                continue;
            }
            let Ok(ft) = entry
                .file_type()
                .or_else(|_| fs::symlink_metadata(&path).map(|m| m.file_type()))
            else {
                continue;
            };
            let ok = if ft.is_symlink() {
                fs::remove_file(&path).is_ok()
            } else if ft.is_dir() {
                remove_dir_bounded_no_follow(
                    &path,
                    LEGACY_CLEANUP_MAX_DEPTH,
                    LEGACY_CLEANUP_MAX_ENTRIES,
                )
            } else {
                fs::remove_file(&path).is_ok()
            };
            if ok {
                cleaned += 1;
            }
        }
        let _ = fs::remove_dir(&legacy_tmp_dir);
    }

    let rollback_root = updates_dir.join(ROLLBACK_BACKUP_DIR_NAME);
    let rollback_is_real_dir = fs::symlink_metadata(&rollback_root)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir());
    if rollback_is_real_dir {
        cleaned += cleanup_stale_backup_dirs(&rollback_root, keep_backup_dir);
        if keep_backup_dir.is_none() {
            let _ = fs::remove_dir(&rollback_root);
        }
    }

    if let Some(target) = target_dir {
        let target_is_real_dir = fs::symlink_metadata(target)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir());
        if target_is_real_dir {
            cleaned += cleanup_rollback_backups(target);
        }
    }

    cleaned
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedReplacementEntry {
    pub relative_path: String,
    pub staged_path: PathBuf,
    pub sha256: String,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedTransactionManifest {
    pub schema_version: u32,
    pub target_version: String,
    pub entries: Vec<StagedReplacementEntry>,
    #[serde(default)]
    pub removed_files: Vec<String>,
}

impl StagedTransactionManifest {
    pub fn write_to_path(&self, path: &Path) -> UpdaterResult<()> {
        let json = serde_json::to_vec_pretty(self).map_err(|err| {
            UpdaterError::Handoff(format!("failed to serialize staged manifest: {err}"))
        })?;
        write_file_atomic_no_follow(path, &json, MAX_STAGED_MANIFEST_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdateHandoff {
    pub schema_version: u32,
    pub target_version: String,
    pub staging_dir: PathBuf,
    pub staged_manifest_path: PathBuf,
    pub target_dir: PathBuf,
    pub relaunch_exe: PathBuf,
    pub updater_binary: PathBuf,
    pub log_file: PathBuf,
    pub created_at_unix_secs: u64,
    pub expires_at_unix_secs: u64,
    pub requires_elevation: bool,
    #[serde(default)]
    pub skip_installer_version_sync: bool,
}

impl PendingUpdateHandoff {
    #[must_use]
    pub fn file_path(updates_dir: &Path) -> PathBuf {
        updates_dir.join(PENDING_HANDOFF_FILE_NAME)
    }

    fn validate_fields(&self) -> UpdaterResult<()> {
        if self.schema_version != HANDOFF_SCHEMA_VERSION {
            return Err(UpdaterError::Handoff(format!(
                "unsupported pending handoff schema version: {}",
                self.schema_version
            )));
        }
        validate_target_version(&self.target_version)?;
        validate_path_syntax("staging_dir", &self.staging_dir, true)?;
        validate_path_syntax("staged_manifest_path", &self.staged_manifest_path, true)?;
        validate_path_syntax("target_dir", &self.target_dir, true)?;
        validate_path_syntax("relaunch_exe", &self.relaunch_exe, true)?;
        validate_path_syntax("updater_binary", &self.updater_binary, true)?;
        validate_path_syntax("log_file", &self.log_file, true)?;

        if !self.staged_manifest_path.starts_with(&self.staging_dir) {
            return Err(UpdaterError::Handoff(format!(
                "staged_manifest_path `{}` must reside inside staging_dir `{}`",
                self.staged_manifest_path.display(),
                self.staging_dir.display()
            )));
        }
        if self.created_at_unix_secs == 0 || self.expires_at_unix_secs == 0 {
            return Err(UpdaterError::Handoff(String::from(
                "handoff timestamps must be non-zero Unix seconds",
            )));
        }
        if self.expires_at_unix_secs < self.created_at_unix_secs {
            return Err(UpdaterError::Handoff(String::from(
                "handoff expires_at_unix_secs precedes created_at_unix_secs",
            )));
        }
        if self.expires_at_unix_secs - self.created_at_unix_secs > MAX_HANDOFF_TTL_SECS {
            return Err(UpdaterError::Handoff(format!(
                "handoff TTL exceeds maximum allowed duration ({MAX_HANDOFF_TTL_SECS} seconds)"
            )));
        }
        Ok(())
    }

    pub fn persist_atomic(&self, updates_dir: &Path) -> UpdaterResult<PathBuf> {
        validate_path_syntax("updates_dir", updates_dir, false)?;
        self.validate_fields()?;
        let path = Self::file_path(updates_dir);
        let json = serde_json::to_vec_pretty(self).map_err(|err| {
            UpdaterError::Handoff(format!("failed to serialize pending handoff: {err}"))
        })?;
        write_file_atomic_no_follow(&path, &json, MAX_PENDING_HANDOFF_BYTES)?;
        Ok(path)
    }

    pub fn load_if_present(updates_dir: &Path) -> UpdaterResult<Option<Self>> {
        validate_path_syntax("updates_dir", updates_dir, false)?;
        match fs::symlink_metadata(updates_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(UpdaterError::Handoff(format!(
                        "refusing to read handoff state from symlink directory `{}`",
                        updates_dir.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(UpdaterError::Handoff(format!(
                        "updates_dir is not a directory: `{}`",
                        updates_dir.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(UpdaterError::Io(err)),
        }

        let path = Self::file_path(updates_dir);
        let Some(raw) = read_bounded_regular_file_utf8(&path, MAX_PENDING_HANDOFF_BYTES)? else {
            return Ok(None);
        };
        let parsed: Self = serde_json::from_str(&raw).map_err(|err| {
            UpdaterError::Handoff(format!("corrupted pending-update.json: {err}"))
        })?;
        parsed.validate_fields()?;
        Ok(Some(parsed))
    }

    pub fn remove_if_present(updates_dir: &Path) -> UpdaterResult<()> {
        validate_path_syntax("updates_dir", updates_dir, false)?;
        match fs::symlink_metadata(updates_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(UpdaterError::Handoff(format!(
                        "refusing to remove handoff state inside symlink directory `{}`",
                        updates_dir.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(UpdaterError::Io(err)),
        }

        let path = Self::file_path(updates_dir);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(UpdaterError::Io(err)),
        }
    }

    pub fn validate(&self, now_unix_secs: u64) -> UpdaterResult<()> {
        self.validate_fields()?;
        if now_unix_secs > self.expires_at_unix_secs {
            return Err(UpdaterError::Handoff(String::from(
                "pending update handoff has expired",
            )));
        }

        let staging_meta = fs::symlink_metadata(&self.staging_dir).map_err(|_| {
            UpdaterError::Handoff(format!(
                "staging directory missing: `{}`",
                self.staging_dir.display()
            ))
        })?;
        if staging_meta.file_type().is_symlink() || !staging_meta.file_type().is_dir() {
            return Err(UpdaterError::Handoff(format!(
                "staging directory must be a non-symlink directory: `{}`",
                self.staging_dir.display()
            )));
        }

        let manifest_meta = fs::symlink_metadata(&self.staged_manifest_path).map_err(|_| {
            UpdaterError::Handoff(format!(
                "staged manifest missing: `{}`",
                self.staged_manifest_path.display()
            ))
        })?;
        if manifest_meta.file_type().is_symlink() || !manifest_meta.file_type().is_file() {
            return Err(UpdaterError::Handoff(format!(
                "staged manifest must be a regular non-symlink file: `{}`",
                self.staged_manifest_path.display()
            )));
        }
        if manifest_meta.len() > MAX_STAGED_MANIFEST_BYTES as u64 {
            return Err(UpdaterError::Handoff(format!(
                "staged manifest exceeds maximum allowed size ({} > {MAX_STAGED_MANIFEST_BYTES} bytes)",
                manifest_meta.len()
            )));
        }

        let updater_meta = fs::symlink_metadata(&self.updater_binary).map_err(|_| {
            UpdaterError::Handoff(format!(
                "external updater binary missing: `{}`",
                self.updater_binary.display()
            ))
        })?;
        if updater_meta.file_type().is_symlink() || !updater_meta.file_type().is_file() {
            return Err(UpdaterError::Handoff(format!(
                "external updater binary must be a regular non-symlink file: `{}`",
                self.updater_binary.display()
            )));
        }

        if let Ok(target_meta) = fs::symlink_metadata(&self.target_dir)
            && (target_meta.file_type().is_symlink() || !target_meta.file_type().is_dir())
        {
            return Err(UpdaterError::Handoff(format!(
                "target directory must be a non-symlink directory: `{}`",
                self.target_dir.display()
            )));
        }
        if let Ok(relaunch_meta) = fs::symlink_metadata(&self.relaunch_exe)
            && (relaunch_meta.file_type().is_symlink() || relaunch_meta.file_type().is_dir())
        {
            return Err(UpdaterError::Handoff(format!(
                "relaunch executable must not be a symlink or directory: `{}`",
                self.relaunch_exe.display()
            )));
        }
        if let Ok(log_meta) = fs::symlink_metadata(&self.log_file)
            && (log_meta.file_type().is_symlink() || log_meta.file_type().is_dir())
        {
            return Err(UpdaterError::Handoff(format!(
                "updater log_file must not be a symlink or directory: `{}`",
                self.log_file.display()
            )));
        }

        Ok(())
    }

    #[must_use]
    pub fn build_launch_args(
        &self,
        wait_pid: u32,
        wait_timeout_ms: u64,
        backup_dir: &Path,
    ) -> Vec<String> {
        let mut args = Vec::with_capacity(if self.skip_installer_version_sync {
            15
        } else {
            14
        });
        args.push(String::from("--wait-pid"));
        args.push(wait_pid.to_string());
        args.push(String::from("--wait-timeout-ms"));
        args.push(wait_timeout_ms.to_string());
        args.push(String::from("--manifest"));
        args.push(self.staged_manifest_path.to_string_lossy().into_owned());
        args.push(String::from("--target-dir"));
        args.push(self.target_dir.to_string_lossy().into_owned());
        args.push(String::from("--backup-dir"));
        args.push(backup_dir.to_string_lossy().into_owned());
        args.push(String::from("--relaunch"));
        args.push(self.relaunch_exe.to_string_lossy().into_owned());
        args.push(String::from("--log-file"));
        args.push(self.log_file.to_string_lossy().into_owned());
        if self.skip_installer_version_sync {
            args.push(String::from("--skip-installer-version-sync"));
        }
        args
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterLaunchPlan {
    pub updater_binary: PathBuf,
    pub args: Vec<String>,
    pub requires_elevation: bool,
}

pub trait ProcessLauncher: Send + Sync {
    fn launch(&self, plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessLauncher;

impl ProcessLauncher for SystemProcessLauncher {
    fn launch(&self, plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>> {
        if plan.requires_elevation {
            return launch_elevated(plan);
        }

        match Command::new(&plan.updater_binary).args(&plan.args).spawn() {
            Ok(child) => Ok(Some(child.id())),
            Err(err) if cfg!(windows) && err.raw_os_error() == Some(740) => {
                unbound_updater_core::launch_executable(&plan.updater_binary, &plan.args, None)
                    .map_err(|e| UpdaterError::Handoff(e.to_string()))
            }
            Err(err) => Err(UpdaterError::Handoff(format!(
                "failed to spawn external updater `{}`: {err}",
                plan.updater_binary.display()
            ))),
        }
    }
}

#[cfg(windows)]
fn launch_elevated(plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    debug_assert_eq!(SW_SHOWNORMAL.0, WINDOWS_ELEVATED_SHOW_CMD);

    let file_wide: Vec<u16> = plan
        .updater_binary
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let params_str = format_windows_command_line(&plan.args);
    let params_wide: Vec<u16> = params_str
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let hinst = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(file_wide.as_ptr()),
            PCWSTR(params_wide.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = hinst.0 as isize;
    if code <= 32 {
        return Err(UpdaterError::Handoff(format!(
            "UAC ShellExecuteW(\"runas\") failed or was cancelled by user (code={code})"
        )));
    }
    Ok(None)
}

#[cfg(not(windows))]
fn launch_elevated(_plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>> {
    Err(UpdaterError::Handoff(String::from(
        "elevated UAC relaunch is only supported on Windows",
    )))
}

#[must_use]
pub fn format_windows_command_line(args: &[String]) -> String {
    unbound_updater_core::format_windows_command_line(args)
}

pub fn prepare_external_updater_launch(
    handoff: &PendingUpdateHandoff,
    updates_dir: &Path,
    wait_pid: u32,
    wait_timeout_ms: u64,
    known_capability: Option<InstallCapability>,
) -> UpdaterResult<ExternalUpdaterLaunchPlan> {
    if wait_pid == 0 {
        return Err(UpdaterError::Handoff(String::from(
            "wait_pid must be greater than 0",
        )));
    }
    if wait_timeout_ms == 0 || wait_timeout_ms > MAX_WAIT_TIMEOUT_MS {
        return Err(UpdaterError::Handoff(format!(
            "wait_timeout_ms must be within 1..={MAX_WAIT_TIMEOUT_MS}, got {wait_timeout_ms}"
        )));
    }
    validate_path_syntax("updates_dir", updates_dir, false)?;

    let now = current_unix_secs();
    handoff.validate(now)?;

    let capability = resolve_handoff_capability(handoff, known_capability);
    if !capability.allows_in_place_update() {
        return Err(UpdaterError::ManagedReadOnlyInstall {
            target_dir: handoff.target_dir.to_string_lossy().into_owned(),
        });
    }

    let backup_dir = build_rollback_backup_dir(updates_dir, &handoff.target_version, now);
    let _ =
        cleanup_legacy_updater_artifacts(updates_dir, Some(&handoff.target_dir), Some(&backup_dir));

    Ok(ExternalUpdaterLaunchPlan {
        updater_binary: handoff.updater_binary.clone(),
        args: handoff.build_launch_args(wait_pid, wait_timeout_ms, &backup_dir),
        requires_elevation: handoff.requires_elevation || capability.requires_elevation(),
    })
}

pub fn commit_and_launch_updater(
    handoff: &PendingUpdateHandoff,
    updates_dir: &Path,
    launcher: &dyn ProcessLauncher,
    known_capability: Option<InstallCapability>,
) -> UpdaterResult<ExternalUpdaterLaunchPlan> {
    let plan = prepare_external_updater_launch(
        handoff,
        updates_dir,
        std::process::id(),
        DEFAULT_WAIT_TIMEOUT_MS,
        known_capability,
    )?;
    let _ = launcher.launch(&plan)?;
    let _ = PendingUpdateHandoff::remove_if_present(updates_dir);
    Ok(plan)
}

pub fn run_exit_handoff(
    updates_dir: &Path,
    launcher: &dyn ProcessLauncher,
    known_capability: Option<InstallCapability>,
) -> UpdaterResult<Option<ExternalUpdaterLaunchPlan>> {
    let Some(handoff) = PendingUpdateHandoff::load_if_present(updates_dir)? else {
        return Ok(None);
    };
    let plan = commit_and_launch_updater(&handoff, updates_dir, launcher, known_capability)?;
    Ok(Some(plan))
}

#[must_use]
pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct RecordingLauncher {
        launched: Arc<Mutex<Vec<ExternalUpdaterLaunchPlan>>>,
    }

    impl ProcessLauncher for RecordingLauncher {
        fn launch(&self, plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>> {
            self.launched.lock().unwrap().push(plan.clone());
            Ok(Some(4242))
        }
    }

    fn unique_dir(label: &str) -> PathBuf {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "unbound-updater-handoff-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_valid_handoff(root: &Path) -> (PathBuf, PathBuf, PathBuf, PendingUpdateHandoff) {
        let updates_dir = root.join("updates");
        let staging_dir = updates_dir.join("staging").join("2.0.0");
        let target_dir = root.join("app");
        fs::create_dir_all(&staging_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        let staged_manifest = staging_dir.join(STAGED_MANIFEST_FILE_NAME);
        fs::write(&staged_manifest, "{}").unwrap();
        let updater_bin = target_dir.join("pengj-updater-bin");
        fs::write(&updater_bin, b"fake-updater").unwrap();

        let now = current_unix_secs();
        let handoff = PendingUpdateHandoff {
            schema_version: HANDOFF_SCHEMA_VERSION,
            target_version: String::from("2.0.0"),
            staging_dir,
            staged_manifest_path: staged_manifest,
            target_dir: target_dir.clone(),
            relaunch_exe: target_dir.join("my-app"),
            updater_binary: updater_bin.clone(),
            log_file: updates_dir.join(DEFAULT_UPDATER_LOG_FILE_NAME),
            created_at_unix_secs: now,
            expires_at_unix_secs: now + DEFAULT_HANDOFF_TTL_SECS,
            requires_elevation: false,
            skip_installer_version_sync: false,
        };
        (updates_dir, target_dir, updater_bin, handoff)
    }

    #[test]
    fn classify_install_capability_covers_all_three_boundaries() {
        assert_eq!(
            classify_install_capability(Path::new("/home/user/app"), true, false),
            InstallCapability::WritableUserOrPortable
        );
        assert_eq!(
            classify_install_capability(Path::new("C:\\Program Files\\MyApp"), false, true),
            InstallCapability::RequiresElevationUac
        );
        assert_eq!(
            classify_install_capability(Path::new("/usr/lib/myapp"), true, false),
            InstallCapability::ManagedReadOnly
        );
        assert_eq!(
            classify_install_capability(Path::new("/opt/myapp"), false, false),
            InstallCapability::ManagedReadOnly
        );
    }

    #[test]
    fn pending_handoff_persists_validates_and_launches_in_place_without_runner_copy() {
        let root = unique_dir("exit-hook");
        let (updates_dir, _target_dir, updater_bin, handoff) = make_valid_handoff(&root);

        let saved = handoff.persist_atomic(&updates_dir).unwrap();
        assert!(saved.is_file());

        let launched = Arc::new(Mutex::new(Vec::new()));
        let launcher = RecordingLauncher {
            launched: Arc::clone(&launched),
        };
        assert!(launched.lock().unwrap().is_empty());

        let plan = run_exit_handoff(
            &updates_dir,
            &launcher,
            Some(InstallCapability::WritableUserOrPortable),
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan.updater_binary, updater_bin);
        assert!(!updates_dir.join(LEGACY_TMP_DIR_NAME).exists());

        assert!(plan.args.contains(&String::from("--wait-pid")));
        assert!(plan.args.contains(&String::from("--wait-timeout-ms")));
        assert!(plan.args.contains(&String::from("60000")));
        assert!(plan.args.contains(&String::from("--manifest")));
        assert!(plan.args.contains(&String::from("--target-dir")));
        assert!(plan.args.contains(&String::from("--relaunch")));
        assert!(plan.args.contains(&String::from("--log-file")));

        let backup_idx = plan
            .args
            .iter()
            .position(|arg| arg == "--backup-dir")
            .expect("launch args must include --backup-dir");
        let backup_val = &plan.args[backup_idx + 1];
        let expected_prefix = updates_dir
            .join(ROLLBACK_BACKUP_DIR_NAME)
            .join("2.0.0-")
            .to_string_lossy()
            .into_owned();
        assert!(
            backup_val.starts_with(&expected_prefix),
            "unexpected --backup-dir value: {backup_val}"
        );

        assert_eq!(launched.lock().unwrap().len(), 1);
        assert!(!PendingUpdateHandoff::file_path(&updates_dir).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_elevated_show_cmd_uses_shownormal_and_formats_backup_dir_arg() {
        assert_eq!(WINDOWS_ELEVATED_SHOW_CMD, 1);
        #[cfg(windows)]
        {
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            assert_eq!(SW_SHOWNORMAL.0, WINDOWS_ELEVATED_SHOW_CMD);
        }

        let backup_dir =
            PathBuf::from("C:\\Users\\Alice Smith\\updates\\rollback\\2.0.0-1700000000");
        let args = vec![
            String::from("--backup-dir"),
            backup_dir.to_string_lossy().into_owned(),
        ];
        let formatted = format_windows_command_line(&args);
        assert_eq!(
            formatted,
            "--backup-dir \"C:\\Users\\Alice Smith\\updates\\rollback\\2.0.0-1700000000\""
        );
    }

    #[test]
    fn prepare_launch_reuses_capability_without_probing_target_dir() {
        let root = unique_dir("reuse-cap");
        let (updates_dir, target_dir, updater_bin, handoff) = make_valid_handoff(&root);

        let plan = prepare_external_updater_launch(
            &handoff,
            &updates_dir,
            1234,
            DEFAULT_WAIT_TIMEOUT_MS,
            Some(InstallCapability::RequiresElevationUac),
        )
        .unwrap();
        assert_eq!(plan.updater_binary, updater_bin);
        assert!(plan.requires_elevation);

        let probe_files: Vec<_> = fs::read_dir(&target_dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".unbound-updater-write-probe-")
            })
            .collect();
        assert!(probe_files.is_empty());

        let blocked = prepare_external_updater_launch(
            &handoff,
            &updates_dir,
            1234,
            DEFAULT_WAIT_TIMEOUT_MS,
            Some(InstallCapability::ManagedReadOnly),
        );
        assert!(matches!(
            blocked,
            Err(UpdaterError::ManagedReadOnlyInstall { .. })
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_launch_and_cleanup_remove_legacy_runners_and_deferred_backups() {
        let root = unique_dir("legacy-cleanup");
        let (updates_dir, target_dir, _updater_bin, handoff) = make_valid_handoff(&root);

        let legacy_tmp = updates_dir.join(LEGACY_TMP_DIR_NAME);
        fs::create_dir_all(&legacy_tmp).unwrap();
        fs::write(legacy_tmp.join("runner-99-0-updater.exe"), b"old-copy").unwrap();
        fs::write(legacy_tmp.join("runner-100-1-updater"), b"old-copy-2").unwrap();

        let old_rollback = updates_dir
            .join(ROLLBACK_BACKUP_DIR_NAME)
            .join("1.9.0-1699999999");
        fs::create_dir_all(&old_rollback).unwrap();
        fs::write(old_rollback.join("app.exe"), b"old-app").unwrap();

        let fallback_rollback = target_dir
            .join(unbound_updater_core::FALLBACK_ROLLBACK_DIR_NAME)
            .join("run-1-0");
        fs::create_dir_all(&fallback_rollback).unwrap();
        fs::write(fallback_rollback.join("app.exe"), b"fallback-old").unwrap();

        let _plan = prepare_external_updater_launch(
            &handoff,
            &updates_dir,
            5678,
            DEFAULT_WAIT_TIMEOUT_MS,
            Some(InstallCapability::WritableUserOrPortable),
        )
        .unwrap();

        assert!(!legacy_tmp.exists());
        assert!(!old_rollback.exists());
        assert!(
            !target_dir
                .join(unbound_updater_core::FALLBACK_ROLLBACK_DIR_NAME)
                .exists()
        );

        fs::create_dir_all(&legacy_tmp).unwrap();
        fs::write(legacy_tmp.join("runner-200-0-updater.exe"), b"stale").unwrap();
        let unrelated = legacy_tmp.join("keep.txt");
        fs::write(&unrelated, b"keep").unwrap();

        let cleaned = cleanup_legacy_updater_artifacts(&updates_dir, Some(&target_dir), None);
        assert_eq!(cleaned, 1);
        assert!(!legacy_tmp.join("runner-200-0-updater.exe").exists());
        assert!(unrelated.is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expired_handoff_is_rejected() {
        let root = unique_dir("expired");
        let handoff = PendingUpdateHandoff {
            schema_version: HANDOFF_SCHEMA_VERSION,
            target_version: String::from("1.0.1"),
            staging_dir: root.clone(),
            staged_manifest_path: root.join("manifest.json"),
            target_dir: root.clone(),
            relaunch_exe: root.join("app"),
            updater_binary: root.join("updater"),
            log_file: root.join("updater.log"),
            created_at_unix_secs: 100,
            expires_at_unix_secs: 200,
            requires_elevation: false,
            skip_installer_version_sync: false,
        };
        assert!(matches!(
            handoff.validate(500),
            Err(UpdaterError::Handoff(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_if_present_rejects_oversized_file() {
        let root = unique_dir("oversized-handoff");
        let updates_dir = root.join("updates");
        fs::create_dir_all(&updates_dir).unwrap();
        let oversized = vec![b' '; MAX_PENDING_HANDOFF_BYTES + 1];
        fs::write(PendingUpdateHandoff::file_path(&updates_dir), oversized).unwrap();

        let err = PendingUpdateHandoff::load_if_present(&updates_dir)
            .expect_err("oversized pending-update.json must be rejected");
        assert!(matches!(err, UpdaterError::Handoff(_)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn handoff_validation_rejects_traversal_nul_and_invalid_time_or_launch_bounds() {
        let root = unique_dir("field-bounds");
        let (updates_dir, _target_dir, _updater_bin, base) = make_valid_handoff(&root);

        let mut traversal = base.clone();
        traversal.target_dir = root.join("app").join("..").join("escape");
        assert!(matches!(
            traversal.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));

        let mut nul_path = base.clone();
        nul_path.log_file = PathBuf::from(format!("{}/bad\0.log", updates_dir.display()));
        assert!(matches!(
            nul_path.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));

        let mut escaped_manifest = base.clone();
        escaped_manifest.staged_manifest_path = root.join("other-manifest.json");
        assert!(matches!(
            escaped_manifest.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));

        let mut inverted = base.clone();
        inverted.expires_at_unix_secs = inverted.created_at_unix_secs.saturating_sub(1);
        assert!(matches!(
            inverted.validate(base.created_at_unix_secs),
            Err(UpdaterError::Handoff(_))
        ));

        let mut huge_ttl = base.clone();
        huge_ttl.expires_at_unix_secs = huge_ttl.created_at_unix_secs + MAX_HANDOFF_TTL_SECS + 1;
        assert!(matches!(
            huge_ttl.validate(base.created_at_unix_secs),
            Err(UpdaterError::Handoff(_))
        ));

        assert!(matches!(
            prepare_external_updater_launch(
                &base,
                &updates_dir,
                0,
                DEFAULT_WAIT_TIMEOUT_MS,
                Some(InstallCapability::WritableUserOrPortable),
            ),
            Err(UpdaterError::Handoff(_))
        ));
        assert!(matches!(
            prepare_external_updater_launch(
                &base,
                &updates_dir,
                1234,
                MAX_WAIT_TIMEOUT_MS + 1,
                Some(InstallCapability::WritableUserOrPortable),
            ),
            Err(UpdaterError::Handoff(_))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_legacy_runner_enforces_bounded_depth() {
        let root = unique_dir("bounded-depth");
        let updates_dir = root.join("updates");
        let legacy_tmp = updates_dir.join(LEGACY_TMP_DIR_NAME);
        let mut deep_dir = legacy_tmp.join("runner-deep");
        for i in 0..=(LEGACY_CLEANUP_MAX_DEPTH + 2) {
            deep_dir = deep_dir.join(format!("d{i}"));
        }
        fs::create_dir_all(&deep_dir).unwrap();
        let deep_file = deep_dir.join("leaf.txt");
        fs::write(&deep_file, b"too-deep").unwrap();

        let cleaned = cleanup_legacy_updater_artifacts(&updates_dir, None, None);
        assert_eq!(cleaned, 0);
        assert!(deep_file.is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn handoff_persist_load_and_cleanup_do_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let root = unique_dir("symlink-guard");
        let (updates_dir, _target_dir, _updater_bin, handoff) = make_valid_handoff(&root);

        let victim_file = root.join("victim.txt");
        fs::write(&victim_file, b"untouched").unwrap();
        let handoff_path = PendingUpdateHandoff::file_path(&updates_dir);
        symlink(&victim_file, &handoff_path).unwrap();

        assert!(matches!(
            handoff.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));
        assert_eq!(fs::read(&victim_file).unwrap(), b"untouched");

        assert!(matches!(
            PendingUpdateHandoff::load_if_present(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));
        let _ = fs::remove_file(&handoff_path);

        let outside_dir = root.join("outside-secret");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("keep.txt");
        fs::write(&outside_file, b"secret").unwrap();

        let legacy_tmp = updates_dir.join(LEGACY_TMP_DIR_NAME);
        fs::create_dir_all(&legacy_tmp).unwrap();
        let runner_symlink = legacy_tmp.join("runner-symlink-dir");
        symlink(&outside_dir, &runner_symlink).unwrap();

        let cleaned = cleanup_legacy_updater_artifacts(&updates_dir, None, None);
        assert_eq!(cleaned, 1);
        assert!(fs::symlink_metadata(&runner_symlink).is_err());
        assert!(outside_file.is_file());
        assert_eq!(fs::read(&outside_file).unwrap(), b"secret");

        let _ = fs::remove_dir_all(&root);
    }
}
