use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::error::{UpdateError, UpdateResult};

pub const FALLBACK_ROLLBACK_DIR_NAME: &str = ".update-rollback";
pub const CROSS_DEVICE_STAGING_DIR_NAME: &str = ".update-staging";
pub const DEFAULT_TX_LOCK_RETRY_COUNT: u32 = 5;
pub const DEFAULT_TX_LOCK_RETRY_INTERVAL_MS: u64 = 50;
pub const MAX_TRANSACTION_FILES: usize = 16_384;
pub const MAX_DIR_TRAVERSAL_DEPTH: usize = 64;
pub const STREAM_IO_BUFFER_BYTES: usize = 64 * 1024;

const MAX_COPY_DIR_FILES: usize = 65_536;

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformTarget {
    pub os: &'static str,
    pub arch: &'static str,
    pub archive_ext: &'static str,
    pub binary_ext: &'static str,
}

impl PlatformTarget {
    pub fn current() -> UpdateResult<Self> {
        let os = match std::env::consts::OS {
            "windows" => "windows",
            "linux" => "linux",
            "macos" => "macos",
            other => return Err(UpdateError::UnsupportedTarget(other.to_string())),
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "arm64",
            other => return Err(UpdateError::UnsupportedTarget(format!("{os}-{other}"))),
        };
        let (archive_ext, binary_ext) = if os == "windows" {
            ("zip", ".exe")
        } else {
            ("tar.gz", "")
        };
        Ok(Self {
            os,
            arch,
            archive_ext,
            binary_ext,
        })
    }

    #[must_use]
    pub fn asset_name(&self, prefix: &str) -> String {
        format!("{prefix}-{}-{}.{}", self.os, self.arch, self.archive_ext)
    }

    #[must_use]
    pub fn binary_name(&self, stem: &str) -> String {
        format!("{stem}{}", self.binary_ext)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterSpec {
    pub updater_binary: PathBuf,
    pub target_dir: PathBuf,
    pub relaunch_exe: PathBuf,
    pub wait_pid: u32,
    pub staging_dir: Option<PathBuf>,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterHandoff {
    pub updater_binary: PathBuf,
    pub package_path: PathBuf,
    pub target_dir: PathBuf,
    pub relaunch_exe: PathBuf,
    pub expected_sha256: String,
    pub args: Vec<String>,
}

impl ExternalUpdaterHandoff {
    #[must_use]
    pub fn build_spawn_args(
        wait_pid: u32,
        package_path: &Path,
        target_dir: &Path,
        relaunch_exe: &Path,
        expected_sha256: &str,
        extra_args: &[String],
    ) -> Vec<String> {
        let mut args = vec![
            String::from("--wait-pid"),
            wait_pid.to_string(),
            String::from("--package"),
            package_path.to_string_lossy().into_owned(),
            String::from("--target-dir"),
            target_dir.to_string_lossy().into_owned(),
            String::from("--relaunch"),
            relaunch_exe.to_string_lossy().into_owned(),
            String::from("--expected-sha256"),
            expected_sha256.trim().to_ascii_lowercase(),
        ];
        args.extend(extra_args.iter().cloned());
        args
    }

    pub fn spawn(&self) -> UpdateResult<u32> {
        match Command::new(&self.updater_binary).args(&self.args).spawn() {
            Ok(child) => Ok(child.id()),
            Err(err) if crate::external_updater::is_windows_elevation_required(&err) => {
                let pid = crate::external_updater::launch_executable(
                    &self.updater_binary,
                    &self.args,
                    None,
                )?;
                Ok(pid.unwrap_or(0))
            }
            Err(err) => Err(UpdateError::ExternalUpdater(format!(
                "failed to spawn `{}`: {err}",
                self.updater_binary.display()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallLayout {
    SingleBinary {
        install_dir: PathBuf,
        binary_name: String,
        bundle_subdir: Option<String>,
        raw_binary_asset: bool,
    },
    DualBinary {
        install_dir: PathBuf,
        primary_binary: String,
        secondary_binary: String,
        bundle_subdir: Option<String>,
    },
    BinaryWithAssets {
        install_root: PathBuf,
        binary_rel_path: PathBuf,
        binary_name: String,
        assets_dir_name: String,
        bundle_subdir: Option<String>,
    },
    ExternalUpdater(ExternalUpdaterSpec),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReplacement {
    pub staged: PathBuf,
    pub dest: PathBuf,
    pub expected_sha256: Option<String>,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTransactionOptions {
    pub backup_dir: Option<PathBuf>,
    pub target_root: Option<PathBuf>,
    pub lock_retry_count: u32,
    pub lock_retry_interval_ms: u64,
    pub cleanup_backup_on_commit: bool,
}

impl Default for FileTransactionOptions {
    fn default() -> Self {
        Self {
            backup_dir: None,
            target_root: None,
            lock_retry_count: DEFAULT_TX_LOCK_RETRY_COUNT,
            lock_retry_interval_ms: DEFAULT_TX_LOCK_RETRY_INTERVAL_MS,
            cleanup_backup_on_commit: false,
        }
    }
}

impl FileTransactionOptions {
    #[must_use]
    pub fn with_backup_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.backup_dir = Some(dir.into());
        self
    }

    #[must_use]
    pub fn with_target_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.target_root = Some(dir.into());
        self
    }

    #[must_use]
    pub const fn with_lock_retry(mut self, retry_count: u32, retry_interval_ms: u64) -> Self {
        self.lock_retry_count = retry_count;
        self.lock_retry_interval_ms = retry_interval_ms;
        self
    }

    #[must_use]
    pub const fn with_cleanup_backup_on_commit(mut self, cleanup: bool) -> Self {
        self.cleanup_backup_on_commit = cleanup;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicTransactionResult {
    pub replaced_paths: Vec<PathBuf>,
    pub removed_paths: Vec<PathBuf>,
    pub backup_dir: Option<PathBuf>,
    pub lock_retries: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapKind {
    Executable,
    RegularFile,
    Directory,
}

#[derive(Debug, Clone)]
pub(crate) struct SwapEntry {
    pub(crate) staged: PathBuf,
    pub(crate) dest: PathBuf,
    pub(crate) kind: SwapKind,
}

pub(crate) trait TransactionFs {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn sleep(&self, duration: Duration);
}

#[derive(Debug, Default, Clone, Copy)]
struct SystemTransactionFs;

impl TransactionFs for SystemTransactionFs {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

enum CommittedOp {
    Replaced {
        dest: PathBuf,
        backup: Option<PathBuf>,
        kind: SwapKind,
    },
    Removed {
        dest: PathBuf,
        backup: PathBuf,
    },
}

pub fn apply_file_transaction(
    replacements: &[FileReplacement],
    removals: &[PathBuf],
) -> UpdateResult<AtomicTransactionResult> {
    apply_file_transaction_with_options(replacements, removals, &FileTransactionOptions::default())
}

pub fn apply_file_transaction_with_options(
    replacements: &[FileReplacement],
    removals: &[PathBuf],
    options: &FileTransactionOptions,
) -> UpdateResult<AtomicTransactionResult> {
    let fs_ops = SystemTransactionFs;
    apply_file_transaction_with_fs(replacements, removals, options, &fs_ops)
}

pub(crate) fn apply_file_transaction_with_fs(
    replacements: &[FileReplacement],
    removals: &[PathBuf],
    options: &FileTransactionOptions,
    fs_ops: &dyn TransactionFs,
) -> UpdateResult<AtomicTransactionResult> {
    validate_transaction_file_count(replacements.len(), removals.len())?;

    let mut hash_buf: Option<Vec<u8>> = None;
    for rep in replacements {
        if !rep.staged.is_file() {
            return Err(UpdateError::MissingArtifact(
                rep.staged.display().to_string(),
            ));
        }
        if let Some(expected) = &rep.expected_sha256 {
            let buf = hash_buf.get_or_insert_with(|| vec![0u8; STREAM_IO_BUFFER_BYTES]);
            verify_file_sha256_streaming_with_buf(&rep.dest, &rep.staged, expected, buf)?;
        }
    }

    let entries: Vec<SwapEntry> = replacements
        .iter()
        .map(|rep| SwapEntry {
            staged: rep.staged.clone(),
            dest: rep.dest.clone(),
            kind: if rep.executable {
                SwapKind::Executable
            } else {
                SwapKind::RegularFile
            },
        })
        .collect();

    apply_transaction_internal(&entries, removals, &[], options, fs_ops)
}

pub(crate) fn apply_single_package_transaction_with_fs(
    staged: &Path,
    dest: &Path,
    expected_sha256: &str,
    options: &FileTransactionOptions,
    fs_ops: &dyn TransactionFs,
) -> UpdateResult<AtomicTransactionResult> {
    if !staged.is_file() {
        return Err(UpdateError::MissingArtifact(staged.display().to_string()));
    }
    verify_file_sha256_streaming(dest, staged, expected_sha256)?;

    let entries = [SwapEntry {
        staged: staged.to_path_buf(),
        dest: dest.to_path_buf(),
        kind: SwapKind::Executable,
    }];
    let post_verify = [Some(expected_sha256)];
    apply_transaction_internal(&entries, &[], &post_verify, options, fs_ops)
}

fn validate_transaction_file_count(
    replacements_len: usize,
    removals_len: usize,
) -> UpdateResult<()> {
    let total = replacements_len.saturating_add(removals_len);
    if total > MAX_TRANSACTION_FILES {
        return Err(UpdateError::InstallFailed {
            message: format!(
                "transaction file count {total} exceeds limit {MAX_TRANSACTION_FILES}"
            ),
            rolled_back: true,
        });
    }
    Ok(())
}

pub(crate) fn apply_swaps_transactionally(entries: &[SwapEntry]) -> UpdateResult<Vec<PathBuf>> {
    let fs_ops = SystemTransactionFs;
    let result = apply_transaction_internal(
        entries,
        &[],
        &[],
        &FileTransactionOptions::default(),
        &fs_ops,
    )?;
    Ok(result.replaced_paths)
}

pub(crate) fn is_cross_device_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(windows)]
    {
        if err.raw_os_error() == Some(17) {
            return true;
        }
    }
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(18) {
            return true;
        }
    }
    false
}

pub(crate) fn is_lock_contention_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        if matches!(err.raw_os_error(), Some(5 | 32 | 33)) {
            return true;
        }
    }
    false
}

struct BackupState {
    target_root: PathBuf,
    external_dir: Option<PathBuf>,
    fallback_dir: Option<PathBuf>,
    using_fallback: bool,
    used_dir: Option<PathBuf>,
}

impl BackupState {
    fn new(target_root: PathBuf, external_dir: Option<PathBuf>) -> Self {
        let using_fallback = external_dir.is_none();
        Self {
            target_root,
            external_dir,
            fallback_dir: None,
            using_fallback,
            used_dir: None,
        }
    }

    fn move_to_backup(
        &mut self,
        dest: &Path,
        kind: SwapKind,
        options: &FileTransactionOptions,
        fs_ops: &dyn TransactionFs,
        total_retries: &mut u32,
    ) -> io::Result<PathBuf> {
        if !self.using_fallback
            && let Some(ext_root) = self.external_dir.as_deref()
        {
            let backup_path = build_preserved_path(ext_root, &self.target_root, dest);
            if let Some(parent) = backup_path.parent() {
                fs::create_dir_all(parent)?;
            }
            cleanup_path(&backup_path, kind);
            match rename_with_lock_retry(
                dest,
                &backup_path,
                options.lock_retry_count,
                options.lock_retry_interval_ms,
                fs_ops,
                total_retries,
            ) {
                Ok(()) => {
                    if self.used_dir.is_none() {
                        self.used_dir = self.external_dir.clone();
                    }
                    return Ok(backup_path);
                }
                Err(err) if is_cross_device_error(&err) => {
                    self.using_fallback = true;
                }
                Err(err) => return Err(err),
            }
        }

        let fb_root = self.fallback_dir.get_or_insert_with(|| {
            let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
            self.target_root
                .join(FALLBACK_ROLLBACK_DIR_NAME)
                .join(format!("run-{}-{seq}", std::process::id()))
        });
        let backup_path = build_preserved_path(fb_root, &self.target_root, dest);
        if let Some(parent) = backup_path.parent() {
            fs::create_dir_all(parent)?;
        }
        cleanup_path(&backup_path, kind);
        rename_with_lock_retry(
            dest,
            &backup_path,
            options.lock_retry_count,
            options.lock_retry_interval_ms,
            fs_ops,
            total_retries,
        )?;
        if self.used_dir.as_deref() != self.fallback_dir.as_deref() {
            self.used_dir = self.fallback_dir.clone();
        }
        Ok(backup_path)
    }

    fn cleanup_if_empty_fallback(&self) {
        if let Some(fb) = &self.fallback_dir {
            let _ = remove_dir_all_bounded(fb, MAX_DIR_TRAVERSAL_DEPTH);
            let parent = self.target_root.join(FALLBACK_ROLLBACK_DIR_NAME);
            let _ = fs::remove_dir(&parent);
        }
    }
}

fn apply_transaction_internal(
    entries: &[SwapEntry],
    removals: &[PathBuf],
    post_verify_sha256: &[Option<&str>],
    options: &FileTransactionOptions,
    fs_ops: &dyn TransactionFs,
) -> UpdateResult<AtomicTransactionResult> {
    validate_transaction_file_count(entries.len(), removals.len())?;
    if entries.is_empty() && removals.is_empty() {
        return Ok(AtomicTransactionResult {
            replaced_paths: Vec::new(),
            removed_paths: Vec::new(),
            backup_dir: None,
            lock_retries: 0,
        });
    }

    let target_root = options
        .target_root
        .clone()
        .unwrap_or_else(|| infer_target_root(entries, removals));

    let mut backup_state = BackupState::new(target_root.clone(), options.backup_dir.clone());
    let mut cross_dev_staging_run: Option<PathBuf> = None;
    let mut io_buf: Option<Vec<u8>> = None;
    let mut committed: Vec<CommittedOp> = Vec::with_capacity(entries.len() + removals.len());
    let mut replaced_paths = Vec::with_capacity(entries.len());
    let mut removed_paths = Vec::with_capacity(removals.len());
    let mut total_retries = 0u32;

    for (idx, entry) in entries.iter().enumerate() {
        if let Some(parent) = entry.dest.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            let rolled_back = rollback_committed(&committed, options, fs_ops);
            cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());
            return Err(UpdateError::InstallFailed {
                message: format!("failed to create parent dir `{}`: {err}", parent.display()),
                rolled_back,
            });
        }

        let had_existing = fs::symlink_metadata(&entry.dest).is_ok();
        let backup_path = if had_existing {
            match backup_state.move_to_backup(
                &entry.dest,
                entry.kind,
                options,
                fs_ops,
                &mut total_retries,
            ) {
                Ok(path) => Some(path),
                Err(err) => {
                    let rolled_back = rollback_committed(&committed, options, fs_ops);
                    cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());
                    return Err(UpdateError::InstallFailed {
                        message: format!(
                            "failed to move existing `{}` to backup: {err}",
                            entry.dest.display()
                        ),
                        rolled_back,
                    });
                }
            }
        } else {
            None
        };

        if let Err(err) = install_staged_entry(
            entry,
            &target_root,
            &mut cross_dev_staging_run,
            &mut io_buf,
            options,
            fs_ops,
            &mut total_retries,
        ) {
            let mut current_ok = true;
            if let Some(ref backup) = backup_path
                && fs::symlink_metadata(backup).is_ok()
            {
                let mut ignored_retries = 0u32;
                current_ok = rename_with_lock_retry(
                    backup,
                    &entry.dest,
                    options.lock_retry_count,
                    options.lock_retry_interval_ms,
                    fs_ops,
                    &mut ignored_retries,
                )
                .is_ok();
            }
            let prev_ok = rollback_committed(&committed, options, fs_ops);
            cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());
            return Err(UpdateError::InstallFailed {
                message: format!(
                    "failed to move staged artifact into `{}`: {err}",
                    entry.dest.display()
                ),
                rolled_back: current_ok && prev_ok,
            });
        }

        if let Some(Some(expected)) = post_verify_sha256.get(idx) {
            let buf = io_buf.get_or_insert_with(|| vec![0u8; STREAM_IO_BUFFER_BYTES]);
            if let Err(verify_err) =
                verify_file_sha256_streaming_with_buf(&entry.dest, &entry.dest, expected, buf)
            {
                cleanup_path(&entry.dest, entry.kind);
                let mut current_ok = true;
                if let Some(ref backup) = backup_path
                    && fs::symlink_metadata(backup).is_ok()
                {
                    let mut ignored_retries = 0u32;
                    current_ok = rename_with_lock_retry(
                        backup,
                        &entry.dest,
                        options.lock_retry_count,
                        options.lock_retry_interval_ms,
                        fs_ops,
                        &mut ignored_retries,
                    )
                    .is_ok();
                }
                let prev_ok = rollback_committed(&committed, options, fs_ops);
                cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());
                return Err(UpdateError::InstallFailed {
                    message: format!("post-install SHA-256 verification failed: {verify_err}"),
                    rolled_back: current_ok && prev_ok,
                });
            }
        }

        replaced_paths.push(entry.dest.clone());
        committed.push(CommittedOp::Replaced {
            dest: entry.dest.clone(),
            backup: backup_path,
            kind: entry.kind,
        });
    }

    for target in removals {
        let Ok(meta) = fs::symlink_metadata(target) else {
            continue;
        };
        let kind = if meta.is_dir() {
            SwapKind::Directory
        } else {
            SwapKind::RegularFile
        };
        let backup =
            match backup_state.move_to_backup(target, kind, options, fs_ops, &mut total_retries) {
                Ok(path) => path,
                Err(err) => {
                    let rolled_back = rollback_committed(&committed, options, fs_ops);
                    cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());
                    return Err(UpdateError::InstallFailed {
                        message: format!(
                            "failed to move obsolete file `{}` to backup: {err}",
                            target.display()
                        ),
                        rolled_back,
                    });
                }
            };
        removed_paths.push(target.clone());
        committed.push(CommittedOp::Removed {
            dest: target.clone(),
            backup,
        });
    }

    cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());

    let reported_backup_dir = if options.cleanup_backup_on_commit {
        if let Some(ref dir) = backup_state.used_dir {
            let _ = remove_dir_all_bounded(dir, MAX_DIR_TRAVERSAL_DEPTH);
        }
        backup_state.cleanup_if_empty_fallback();
        None
    } else {
        backup_state.used_dir
    };

    Ok(AtomicTransactionResult {
        replaced_paths,
        removed_paths,
        backup_dir: reported_backup_dir,
        lock_retries: total_retries,
    })
}

fn install_staged_entry(
    entry: &SwapEntry,
    target_root: &Path,
    cross_dev_staging_run: &mut Option<PathBuf>,
    io_buf: &mut Option<Vec<u8>>,
    options: &FileTransactionOptions,
    fs_ops: &dyn TransactionFs,
    total_retries: &mut u32,
) -> io::Result<()> {
    #[cfg(unix)]
    if entry.kind == SwapKind::Executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&entry.staged, fs::Permissions::from_mode(0o755));
    }

    match rename_with_lock_retry(
        &entry.staged,
        &entry.dest,
        options.lock_retry_count,
        options.lock_retry_interval_ms,
        fs_ops,
        total_retries,
    ) {
        Ok(()) => {
            #[cfg(unix)]
            if entry.kind == SwapKind::Executable {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&entry.dest, fs::Permissions::from_mode(0o755))?;
            }
            Ok(())
        }
        Err(err) if is_cross_device_error(&err) => {
            let staging_root = cross_dev_staging_run.get_or_insert_with(|| {
                let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
                target_root
                    .join(CROSS_DEVICE_STAGING_DIR_NAME)
                    .join(format!("run-{}-{seq}", std::process::id()))
            });
            let staged_copy = build_preserved_path(staging_root, target_root, &entry.dest);
            if let Some(parent) = staged_copy.parent() {
                fs::create_dir_all(parent)?;
            }
            cleanup_path(&staged_copy, entry.kind);

            let buf = io_buf.get_or_insert_with(|| vec![0u8; STREAM_IO_BUFFER_BYTES]);
            let copy_res = match entry.kind {
                SwapKind::Executable | SwapKind::RegularFile => {
                    copy_file_streaming(&entry.staged, &staged_copy, buf).map(|_| ())
                }
                SwapKind::Directory => copy_dir_bounded(
                    &entry.staged,
                    &staged_copy,
                    MAX_DIR_TRAVERSAL_DEPTH,
                    MAX_COPY_DIR_FILES,
                    buf,
                ),
            };
            if let Err(copy_err) = copy_res {
                cleanup_path(&staged_copy, entry.kind);
                return Err(copy_err);
            }
            #[cfg(unix)]
            if entry.kind == SwapKind::Executable {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&staged_copy, fs::Permissions::from_mode(0o755))?;
            }

            if let Err(rename_err) = rename_with_lock_retry(
                &staged_copy,
                &entry.dest,
                options.lock_retry_count,
                options.lock_retry_interval_ms,
                fs_ops,
                total_retries,
            ) {
                cleanup_path(&staged_copy, entry.kind);
                return Err(rename_err);
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn rename_with_lock_retry(
    from: &Path,
    to: &Path,
    max_retries: u32,
    initial_interval_ms: u64,
    fs_ops: &dyn TransactionFs,
    total_retries: &mut u32,
) -> io::Result<()> {
    let mut attempt = 0u32;
    loop {
        match fs_ops.rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if is_lock_contention_error(&err) && attempt < max_retries => {
                attempt += 1;
                *total_retries = total_retries.saturating_add(1);
                if initial_interval_ms > 0 {
                    let backoff_ms = initial_interval_ms.saturating_mul(u64::from(attempt.min(4)));
                    fs_ops.sleep(Duration::from_millis(backoff_ms));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn build_preserved_path(container_root: &Path, target_root: &Path, dest: &Path) -> PathBuf {
    if let Ok(rel) = dest.strip_prefix(target_root)
        && !rel.as_os_str().is_empty()
    {
        return container_root.join(rel);
    }
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = dest
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("artifact"));
    container_root
        .join("_external")
        .join(seq.to_string())
        .join(file_name)
}

fn infer_target_root(entries: &[SwapEntry], removals: &[PathBuf]) -> PathBuf {
    let mut parents = entries
        .iter()
        .map(|e| e.dest.parent().unwrap_or_else(|| Path::new(".")))
        .chain(
            removals
                .iter()
                .map(|p| p.parent().unwrap_or_else(|| Path::new("."))),
        );

    let Some(first) = parents.next() else {
        return PathBuf::from(".");
    };
    let mut common: Vec<Component<'_>> = first.components().collect();
    for path in parents {
        let shared = common
            .iter()
            .zip(path.components())
            .take_while(|(a, b)| *a == b)
            .count();
        common.truncate(shared);
        if common.is_empty() {
            break;
        }
    }
    if common.is_empty() {
        first.to_path_buf()
    } else {
        common.iter().collect()
    }
}

fn cleanup_cross_dev_staging(target_root: &Path, run_dir: Option<&Path>) {
    if let Some(dir) = run_dir {
        let _ = remove_dir_all_bounded(dir, MAX_DIR_TRAVERSAL_DEPTH);
        let parent = target_root.join(CROSS_DEVICE_STAGING_DIR_NAME);
        let _ = fs::remove_dir(&parent);
    }
}

fn copy_file_streaming(src: &Path, dst: &Path, buf: &mut [u8]) -> io::Result<u64> {
    let mut reader = fs::File::open(src)?;
    let src_perms = reader.metadata()?.permissions();
    let mut writer = fs::File::create(dst)?;
    let mut total = 0u64;
    loop {
        match reader.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                writer.write_all(&buf[..n])?;
                total = total.saturating_add(n as u64);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    writer.flush()?;
    let _ = fs::set_permissions(dst, src_perms);
    Ok(total)
}

fn copy_dir_bounded(
    src: &Path,
    dst: &Path,
    max_depth: usize,
    max_files: usize,
    io_buf: &mut [u8],
) -> io::Result<()> {
    let mut stack: Vec<(PathBuf, PathBuf, usize)> = vec![(src.to_path_buf(), dst.to_path_buf(), 0)];
    let mut copied_files = 0usize;

    while let Some((cur_src, cur_dst, depth)) = stack.pop() {
        if depth > max_depth {
            return Err(io::Error::other(format!(
                "directory copy depth exceeded limit ({max_depth}) at `{}`",
                cur_src.display()
            )));
        }
        fs::create_dir_all(&cur_dst)?;
        for entry in fs::read_dir(&cur_src)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let from = entry.path();
            let to = cur_dst.join(entry.file_name());
            if file_type.is_dir() {
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    return Err(io::Error::other(format!(
                        "directory copy depth exceeded limit ({max_depth}) at `{}`",
                        from.display()
                    )));
                }
                stack.push((from, to, next_depth));
            } else {
                copied_files += 1;
                if copied_files > max_files {
                    return Err(io::Error::other(format!(
                        "directory copy file count exceeded limit ({max_files})"
                    )));
                }
                copy_file_streaming(&from, &to, io_buf)?;
            }
        }
    }
    Ok(())
}

fn remove_dir_all_bounded(root: &Path, max_depth: usize) -> io::Result<()> {
    let meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return fs::remove_file(root);
    }

    let mut stack: Vec<(PathBuf, usize, bool)> = vec![(root.to_path_buf(), 0, false)];
    while let Some((dir, depth, expanded)) = stack.pop() {
        if expanded {
            fs::remove_dir(&dir)?;
            continue;
        }
        if depth > max_depth {
            return Err(io::Error::other(format!(
                "directory cleanup depth exceeded limit ({max_depth}) at `{}`",
                dir.display()
            )));
        }
        stack.push((dir.clone(), depth, true));
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let child = entry.path();
            if file_type.is_symlink() || !file_type.is_dir() {
                fs::remove_file(&child)?;
            } else {
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    return Err(io::Error::other(format!(
                        "directory cleanup depth exceeded limit ({max_depth}) at `{}`",
                        child.display()
                    )));
                }
                stack.push((child, next_depth, false));
            }
        }
    }
    Ok(())
}

type StreamingSha256 = crate::checksum::Sha256Hasher;

pub(crate) fn verify_file_sha256_streaming(
    asset_path: &Path,
    file_path: &Path,
    expected_hex: &str,
) -> UpdateResult<String> {
    let mut buf = vec![0u8; STREAM_IO_BUFFER_BYTES];
    verify_file_sha256_streaming_with_buf(asset_path, file_path, expected_hex, &mut buf)
}

pub(crate) fn verify_file_sha256_streaming_with_buf(
    asset_path: &Path,
    file_path: &Path,
    expected_hex: &str,
    buf: &mut [u8],
) -> UpdateResult<String> {
    let mut file = fs::File::open(file_path)?;
    let mut hasher = StreamingSha256::new();
    loop {
        match file.read(buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(UpdateError::Io(err)),
        }
    }
    let actual = hasher.finalize_hex();
    let expected_trimmed = expected_hex.trim();
    if !actual.eq_ignore_ascii_case(expected_trimmed) {
        return Err(UpdateError::ChecksumMismatch {
            asset: asset_path.display().to_string(),
            expected: expected_trimmed.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(actual)
}

fn rollback_committed(
    committed: &[CommittedOp],
    options: &FileTransactionOptions,
    fs_ops: &dyn TransactionFs,
) -> bool {
    let mut all_ok = true;
    let mut ignored_retries = 0u32;
    for item in committed.iter().rev() {
        match item {
            CommittedOp::Replaced { dest, backup, kind } => {
                if fs::symlink_metadata(dest).is_ok() {
                    cleanup_path(dest, *kind);
                }
                if let Some(backup_path) = backup
                    && fs::symlink_metadata(backup_path).is_ok()
                {
                    if let Some(parent) = dest.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if rename_with_lock_retry(
                        backup_path,
                        dest,
                        options.lock_retry_count,
                        options.lock_retry_interval_ms,
                        fs_ops,
                        &mut ignored_retries,
                    )
                    .is_err()
                    {
                        all_ok = false;
                    }
                }
            }
            CommittedOp::Removed { dest, backup } => {
                if fs::symlink_metadata(backup).is_ok() {
                    if let Some(parent) = dest.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if rename_with_lock_retry(
                        backup,
                        dest,
                        options.lock_retry_count,
                        options.lock_retry_interval_ms,
                        fs_ops,
                        &mut ignored_retries,
                    )
                    .is_err()
                    {
                        all_ok = false;
                    }
                }
            }
        }
    }
    all_ok
}

fn cleanup_path(path: &Path, kind: SwapKind) {
    if fs::symlink_metadata(path).is_err() {
        return;
    }
    match kind {
        SwapKind::Executable | SwapKind::RegularFile => {
            let _ = fs::remove_file(path);
        }
        SwapKind::Directory => {
            let _ = remove_dir_all_bounded(path, MAX_DIR_TRAVERSAL_DEPTH);
        }
    }
}

#[must_use]
pub fn cleanup_old_backups(dir: &Path, target_name: &str) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let exact_old = format!("{target_name}.old");
    let prefix_old = format!("{target_name}.old-");
    let prefix_bak = format!("{target_name}.bak-");
    let incoming_prefix = format!(".{target_name}.incoming-");
    let mut removed = 0usize;

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name != exact_old
            && !name.starts_with(&prefix_old)
            && !name.starts_with(&prefix_bak)
            && !name.starts_with(&incoming_prefix)
        {
            continue;
        }
        let path = entry.path();
        let is_real_dir = entry
            .file_type()
            .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir());
        let ok = if is_real_dir {
            remove_dir_all_bounded(&path, MAX_DIR_TRAVERSAL_DEPTH).is_ok()
        } else {
            fs::remove_file(&path).is_ok()
        };
        if ok {
            removed += 1;
        }
    }
    removed
}

#[must_use]
pub fn cleanup_rollback_backups(target_root: &Path) -> usize {
    let mut cleaned = 0usize;
    for hidden_name in [FALLBACK_ROLLBACK_DIR_NAME, CROSS_DEVICE_STAGING_DIR_NAME] {
        let container = target_root.join(hidden_name);
        cleaned += cleanup_stale_backup_dirs(&container, None);
        let _ = fs::remove_dir(&container);
    }
    cleaned
}

#[must_use]
pub fn cleanup_stale_backup_dirs(backup_parent: &Path, keep_dir: Option<&Path>) -> usize {
    let Ok(entries) = fs::read_dir(backup_parent) else {
        return 0;
    };
    let mut cleaned = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(keep) = keep_dir
            && path == keep
        {
            continue;
        }
        let is_real_dir = entry
            .file_type()
            .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir());
        let ok = if is_real_dir {
            remove_dir_all_bounded(&path, MAX_DIR_TRAVERSAL_DEPTH).is_ok()
        } else {
            fs::remove_file(&path).is_ok()
        };
        if ok {
            cleaned += 1;
        }
    }
    cleaned
}

pub(crate) fn locate_extracted_file(
    extract_dir: &Path,
    bundle_subdir: Option<&str>,
    file_name: &str,
) -> Option<PathBuf> {
    if let Some(sub) = bundle_subdir {
        let nested = extract_dir.join(sub).join(file_name);
        if nested.is_file() {
            return Some(nested);
        }
    }
    let flat = extract_dir.join(file_name);
    if flat.is_file() {
        return Some(flat);
    }
    None
}

pub(crate) fn locate_extracted_dir(
    extract_dir: &Path,
    bundle_subdir: Option<&str>,
    dir_name: &str,
) -> Option<PathBuf> {
    if let Some(sub) = bundle_subdir {
        let nested = extract_dir.join(sub).join(dir_name);
        if nested.is_dir() {
            return Some(nested);
        }
    }
    let flat = extract_dir.join(dir_name);
    if flat.is_dir() {
        return Some(flat);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::sha256_hex;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    static LAYOUT_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let seq = LAYOUT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pengj-updater-layout-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_test_file(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&path, bytes).expect("write file");
        path
    }

    fn collect_all_names(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                out.push(entry.file_name().to_string_lossy().into_owned());
                if path.is_dir() {
                    stack.push(path);
                }
            }
        }
        out
    }

    fn cross_device_io_error() -> io::Error {
        #[cfg(windows)]
        {
            io::Error::from_raw_os_error(17)
        }
        #[cfg(unix)]
        {
            io::Error::from_raw_os_error(18)
        }
        #[cfg(not(any(windows, unix)))]
        {
            io::Error::new(io::ErrorKind::CrossesDevices, "cross-device link")
        }
    }

    fn lock_io_error() -> io::Error {
        #[cfg(windows)]
        {
            io::Error::from_raw_os_error(32)
        }
        #[cfg(not(windows))]
        {
            io::Error::new(io::ErrorKind::PermissionDenied, "file busy")
        }
    }

    #[derive(Default)]
    struct MockTxFs {
        cross_device_dest_prefixes: Vec<PathBuf>,
        cross_device_src_prefixes: Vec<PathBuf>,
        lock_failures: Mutex<BTreeMap<PathBuf, u32>>,
        sleeps: Mutex<Vec<Duration>>,
    }

    impl TransactionFs for MockTxFs {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if self
                .cross_device_dest_prefixes
                .iter()
                .any(|p| to.starts_with(p))
                || self
                    .cross_device_src_prefixes
                    .iter()
                    .any(|p| from.starts_with(p))
            {
                return Err(cross_device_io_error());
            }

            {
                let mut locks = self.lock_failures.lock().unwrap();
                if let Some(rem) = locks.get_mut(from) {
                    if *rem == u32::MAX {
                        return Err(lock_io_error());
                    }
                    if *rem > 0 {
                        *rem -= 1;
                        return Err(lock_io_error());
                    }
                }
            }

            fs::rename(from, to)
        }

        fn sleep(&self, duration: Duration) {
            self.sleeps.lock().unwrap().push(duration);
        }
    }

    #[test]
    fn cross_device_backup_falls_back_to_target_hidden_rollback_dir_preserving_names() {
        let tmp = TestTempDir::new("exdev-backup");
        let target_dir = tmp.path().join("app");
        let staging_dir = tmp.path().join("staging");
        let external_backup = tmp.path().join("other-drive/rollback");

        write_test_file(&target_dir, "bin/updater.exe", b"updater-v1");
        write_test_file(&target_dir, "legacy/old.dll", b"old-dll");
        let staged_updater = write_test_file(&staging_dir, "updater.exe", b"updater-v2");

        let mock_fs = MockTxFs {
            cross_device_dest_prefixes: vec![external_backup.clone()],
            ..MockTxFs::default()
        };
        let opts = FileTransactionOptions::default()
            .with_backup_dir(&external_backup)
            .with_target_root(&target_dir);

        let reps = vec![FileReplacement {
            staged: staged_updater,
            dest: target_dir.join("bin/updater.exe"),
            expected_sha256: Some(sha256_hex(b"updater-v2")),
            executable: true,
        }];
        let rems = vec![target_dir.join("legacy/old.dll")];

        let tx = apply_file_transaction_with_fs(&reps, &rems, &opts, &mock_fs)
            .expect("cross-device backup should fall back cleanly");
        let used_backup = tx.backup_dir.expect("fallback backup dir recorded");
        assert!(
            used_backup.starts_with(target_dir.join(FALLBACK_ROLLBACK_DIR_NAME)),
            "backup must fall back under target_dir/.update-rollback"
        );
        assert_eq!(
            fs::read(used_backup.join("bin/updater.exe")).unwrap(),
            b"updater-v1"
        );
        assert_eq!(
            fs::read(used_backup.join("legacy/old.dll")).unwrap(),
            b"old-dll"
        );
        assert_eq!(
            fs::read(target_dir.join("bin/updater.exe")).unwrap(),
            b"updater-v2"
        );
        assert!(!target_dir.join("legacy/old.dll").exists());

        for name in collect_all_names(&target_dir) {
            assert!(!name.contains(".old-"), "unexpected .old- file: {name}");
            assert!(!name.contains(".bak-"), "unexpected .bak- file: {name}");
            assert!(
                !name.contains(".incoming-"),
                "unexpected .incoming- file: {name}"
            );
        }

        assert!(used_backup.exists());
        assert_eq!(cleanup_rollback_backups(&target_dir), 1);
        assert!(!target_dir.join(FALLBACK_ROLLBACK_DIR_NAME).exists());
    }

    #[test]
    fn cross_device_staged_copies_via_single_hidden_staging_dir_without_incoming_files() {
        let tmp = TestTempDir::new("exdev-staged");
        let target_dir = tmp.path().join("app");
        let staging_dir = tmp.path().join("other-drive-staging");
        let backup_dir = tmp.path().join("rollback/run1");

        write_test_file(&target_dir, "app.bin", b"v1");
        let staged = write_test_file(&staging_dir, "app.bin", b"v2-cross-dev");

        let mock_fs = MockTxFs {
            cross_device_src_prefixes: vec![staging_dir.clone()],
            ..MockTxFs::default()
        };
        let opts = FileTransactionOptions::default()
            .with_backup_dir(&backup_dir)
            .with_target_root(&target_dir);

        let reps = vec![FileReplacement {
            staged,
            dest: target_dir.join("app.bin"),
            expected_sha256: Some(sha256_hex(b"v2-cross-dev")),
            executable: true,
        }];

        let tx = apply_file_transaction_with_fs(&reps, &[], &opts, &mock_fs)
            .expect("cross-device staged copy succeeds");
        assert_eq!(tx.backup_dir.as_deref(), Some(backup_dir.as_path()));
        assert_eq!(
            fs::read(target_dir.join("app.bin")).unwrap(),
            b"v2-cross-dev"
        );
        assert_eq!(fs::read(backup_dir.join("app.bin")).unwrap(), b"v1");
        assert!(!target_dir.join(CROSS_DEVICE_STAGING_DIR_NAME).exists());
        for name in collect_all_names(&target_dir) {
            assert!(!name.contains(".incoming-"), "unexpected incoming: {name}");
        }
    }

    #[test]
    fn single_file_lock_contention_retries_and_rolls_back_on_exhaustion() {
        let tmp = TestTempDir::new("lock-retry");
        let target_dir = tmp.path().join("app");
        let staging_dir = tmp.path().join("staging");
        let backup_dir = tmp.path().join("rollback/run1");

        let file_a = write_test_file(&target_dir, "a.dll", b"a-v1");
        let file_b = write_test_file(&target_dir, "b.dll", b"b-v1");
        let staged_a = write_test_file(&staging_dir, "a.dll", b"a-v2");
        let staged_b = write_test_file(&staging_dir, "b.dll", b"b-v2");

        let mock_transient = MockTxFs::default();
        mock_transient
            .lock_failures
            .lock()
            .unwrap()
            .insert(file_a.clone(), 2);

        let opts = FileTransactionOptions::default()
            .with_backup_dir(&backup_dir)
            .with_target_root(&target_dir)
            .with_lock_retry(3, 10);

        let reps = vec![
            FileReplacement {
                staged: staged_a,
                dest: file_a.clone(),
                expected_sha256: Some(sha256_hex(b"a-v2")),
                executable: false,
            },
            FileReplacement {
                staged: staged_b,
                dest: file_b.clone(),
                expected_sha256: Some(sha256_hex(b"b-v2")),
                executable: false,
            },
        ];

        let tx = apply_file_transaction_with_fs(&reps, &[], &opts, &mock_transient)
            .expect("transient lock recovers");
        assert_eq!(tx.lock_retries, 2);
        assert_eq!(mock_transient.sleeps.lock().unwrap().len(), 2);
        assert_eq!(fs::read(&file_a).unwrap(), b"a-v2");
        assert_eq!(fs::read(&file_b).unwrap(), b"b-v2");

        let staged_a3 = write_test_file(&staging_dir, "a3.dll", b"a-v3");
        let staged_b3 = write_test_file(&staging_dir, "b3.dll", b"b-v3");
        let backup_dir2 = tmp.path().join("rollback/run2");

        let mock_perm = MockTxFs::default();
        mock_perm
            .lock_failures
            .lock()
            .unwrap()
            .insert(file_b.clone(), u32::MAX);

        let opts2 = FileTransactionOptions::default()
            .with_backup_dir(&backup_dir2)
            .with_target_root(&target_dir)
            .with_lock_retry(2, 5);
        let reps2 = vec![
            FileReplacement {
                staged: staged_a3,
                dest: file_a.clone(),
                expected_sha256: Some(sha256_hex(b"a-v3")),
                executable: false,
            },
            FileReplacement {
                staged: staged_b3,
                dest: file_b.clone(),
                expected_sha256: Some(sha256_hex(b"b-v3")),
                executable: false,
            },
        ];

        let err = apply_file_transaction_with_fs(&reps2, &[], &opts2, &mock_perm)
            .expect_err("persistent lock must fail and roll back");
        assert!(matches!(
            err,
            UpdateError::InstallFailed {
                rolled_back: true,
                ..
            }
        ));
        assert_eq!(mock_perm.sleeps.lock().unwrap().len(), 2);
        assert_eq!(fs::read(&file_a).unwrap(), b"a-v2");
        assert_eq!(fs::read(&file_b).unwrap(), b"b-v2");
    }

    #[test]
    fn streaming_sha256_matches_reference_across_block_and_buffer_boundaries() {
        let tmp = TestTempDir::new("streaming-sha256");
        let sizes = [
            0usize,
            1,
            55,
            56,
            63,
            64,
            65,
            127,
            128,
            STREAM_IO_BUFFER_BYTES - 1,
            STREAM_IO_BUFFER_BYTES,
            STREAM_IO_BUFFER_BYTES + 1,
            STREAM_IO_BUFFER_BYTES * 2 + 137,
        ];
        let mut buf = vec![0u8; STREAM_IO_BUFFER_BYTES];
        for &size in &sizes {
            let payload: Vec<u8> = (0..size)
                .map(|i| u8::try_from((i * 31 + 17) % 251).expect("byte"))
                .collect();
            let expected = sha256_hex(&payload);
            let file_path = write_test_file(tmp.path(), &format!("blob-{size}.bin"), &payload);

            let actual = verify_file_sha256_streaming_with_buf(
                &file_path,
                &file_path,
                &expected.to_ascii_uppercase(),
                &mut buf,
            )
            .expect("streaming sha256 must match reference");
            assert_eq!(actual, expected, "mismatch for size={size}");
        }

        let sample = write_test_file(tmp.path(), "mismatch.bin", b"hello-streaming");
        let err = verify_file_sha256_streaming(&sample, &sample, &"0".repeat(64))
            .expect_err("wrong digest must return ChecksumMismatch");
        assert!(matches!(err, UpdateError::ChecksumMismatch { .. }));
    }

    #[test]
    fn transaction_rejects_file_count_exceeding_hard_limit_without_disk_mutation() {
        let tmp = TestTempDir::new("tx-limit");
        let removals: Vec<PathBuf> = (0..=MAX_TRANSACTION_FILES)
            .map(|idx| tmp.path().join(format!("item-{idx}.bin")))
            .collect();
        let err = apply_file_transaction(&[], &removals)
            .expect_err("transaction exceeding MAX_TRANSACTION_FILES must fail");
        assert!(matches!(
            err,
            UpdateError::InstallFailed {
                rolled_back: true,
                ..
            }
        ));
    }

    #[test]
    fn remove_dir_all_bounded_enforces_depth_limit() {
        let tmp = TestTempDir::new("bounded-remove");
        let nested_root = tmp.path().join("deep");
        let mut cur = nested_root.clone();
        for level in 0..5 {
            cur = cur.join(format!("d{level}"));
        }
        fs::create_dir_all(&cur).expect("create nested dirs");
        write_test_file(&cur, "leaf.txt", b"payload");

        let err = remove_dir_all_bounded(&nested_root, 3)
            .expect_err("depth exceeding max_depth must fail");
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(nested_root.exists());

        remove_dir_all_bounded(&nested_root, 5).expect("depth within limit must succeed");
        assert!(!nested_root.exists());
    }

    #[test]
    fn copy_dir_bounded_enforces_depth_and_file_count_and_streams_large_files() {
        let tmp = TestTempDir::new("bounded-copy");
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        let mut cur = src_dir.clone();
        for level in 0..4 {
            cur = cur.join(format!("l{level}"));
        }
        let large_payload: Vec<u8> = (0..(STREAM_IO_BUFFER_BYTES + 2048))
            .map(|i| u8::try_from(i % 251).expect("byte"))
            .collect();
        write_test_file(&cur, "large.bin", &large_payload);

        let mut io_buf = vec![0u8; STREAM_IO_BUFFER_BYTES];
        let depth_err = copy_dir_bounded(&src_dir, &dst_dir, 2, 100, &mut io_buf)
            .expect_err("copy exceeding max_depth must fail");
        assert_eq!(depth_err.kind(), io::ErrorKind::Other);

        let dst_dir2 = tmp.path().join("dst-limit");
        let count_err = copy_dir_bounded(&src_dir, &dst_dir2, 8, 0, &mut io_buf)
            .expect_err("copy exceeding max_files must fail");
        assert_eq!(count_err.kind(), io::ErrorKind::Other);

        let dst_ok = tmp.path().join("dst-ok");
        copy_dir_bounded(&src_dir, &dst_ok, 8, 100, &mut io_buf)
            .expect("bounded streaming copy should succeed");
        assert_eq!(
            fs::read(dst_ok.join("l0/l1/l2/l3/large.bin")).unwrap(),
            large_payload
        );
    }
}
