//! 延迟重启交接协议（[`PendingUpdateHandoff`]）、安装目录权限边界判定与外部更新器原地拉起器。
//!
//! 核心不变量：
//! - 下载与隔离暂存完成后**绝不提前 `spawn` 外部更新器进程**，仅原子落盘 `updates/pending-update.json`
//!   并交由上层进入 `ReadyToRestart` 状态；
//! - 仅在用户显式触发 `commit_and_restart()` 或宿主退出钩子 `run_exit_handoff()` 检测到有效未过期的
//!   `pending-update.json` 时，才直接从安装目录原地拉起原外部更新器可执行文件，绝不复制到
//!   `updates/tmp/runner-*`；
//! - 拉起前复用已探测的 [`InstallCapability`]（不在安装目录重复写删 `.tmp` 探针），静默清理历史
//!   `updates/tmp/runner-*` 与旧版延迟回滚备份目录，并为外部更新器 CLI 传入
//!   `--backup-dir <updates_dir>/rollback/<ver>-<ts>`；
//! - Windows 受保护目录走 `ShellExecuteW("runas")`（`SW_SHOWNORMAL`）请求 UAC 提权交接，
//!   Linux/macOS 只读受管目录映射为 [`InstallCapability::ManagedReadOnly`] 并阻断原地更新。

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

/// 待应用更新事务清单默认文件名。
pub const PENDING_HANDOFF_FILE_NAME: &str = "pending-update.json";
/// 隔离暂存目录内多文件替换事务清单文件名。
pub const STAGED_MANIFEST_FILE_NAME: &str = "manifest.json";
/// 外部更新器默认等待主进程退出超时（毫秒，60 秒）。
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 60_000;
/// 外部更新器等待主进程退出超时硬上限（毫秒，10 分钟）。
pub const MAX_WAIT_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// 待应用事务默认有效期（秒，7 天）。
pub const DEFAULT_HANDOFF_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// 待应用事务最大允许有效期（秒，30 天）。
pub const MAX_HANDOFF_TTL_SECS: u64 = 30 * 24 * 60 * 60;
/// `pending-update.json` 持久化状态文件读取与写入体积硬上限（64 KiB）。
pub const MAX_PENDING_HANDOFF_BYTES: usize = 64 * 1024;
/// `manifest.json` 隔离暂存事务清单写入与校验体积硬上限（16 MiB）。
pub const MAX_STAGED_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
/// 交接协议中目标版本号最大字节长度。
pub const MAX_HANDOFF_VERSION_LEN: usize = 128;
/// 交接协议中单个路径字段最大字节长度。
pub const MAX_HANDOFF_PATH_LEN: usize = 4096;
/// 旧版 `runner-*` 残留目录安全清理最大递归深度。
pub const LEGACY_CLEANUP_MAX_DEPTH: usize = 8;
/// 旧版 `runner-*` 残留目录安全清理单目录最大遍历条目数。
pub const LEGACY_CLEANUP_MAX_ENTRIES: usize = 4096;
/// 外部更新器默认日志文件名（位于 `updates/updater.log`）。
pub const DEFAULT_UPDATER_LOG_FILE_NAME: &str = "updater.log";
/// 便携版标记文件名（全量兜底解压时必须排除，严禁覆盖）。
pub const PORTABLE_MARKER_FILE_NAME: &str = ".portable";
/// 延迟回滚备份根目录名（位于 `updates/rollback/`）。
pub const ROLLBACK_BACKUP_DIR_NAME: &str = "rollback";
/// 历史临时更新器目录名（位于 `updates/tmp/`，仅用于静默清理旧 `runner-*` 残留）。
pub const LEGACY_TMP_DIR_NAME: &str = "tmp";
/// 历史临时更新器副本文件名前缀（仅用于静默清理旧版本残留）。
pub const LEGACY_RUNNER_PREFIX: &str = "runner-";
/// Windows UAC `ShellExecuteW("runas")` 窗口显示标志值（对应 Win32 `SW_SHOWNORMAL = 1`）。
pub const WINDOWS_ELEVATED_SHOW_CMD: i32 = 1;
/// 待应用事务 Schema 版本号。
pub const HANDOFF_SCHEMA_VERSION: u32 = 1;

static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 目标安装目录权限与更新能力分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallCapability {
    /// 用户可写目录或便携模式目录，可直接原地交接。
    WritableUserOrPortable,
    /// Windows 受保护系统目录（如 `Program Files`），需经 UAC 提权交接。
    RequiresElevationUac,
    /// 只读或包管理器受管目录（如 `/usr`、`/opt`、`/snap`、`/nix/store`），阻断原地更新。
    ManagedReadOnly,
}

impl InstallCapability {
    /// 是否允许执行本地原地下载与重启交接。
    #[must_use]
    pub const fn allows_in_place_update(self) -> bool {
        !matches!(self, Self::ManagedReadOnly)
    }

    /// 是否在重启交接时要求 UAC 提权。
    #[must_use]
    pub const fn requires_elevation(self) -> bool {
        matches!(self, Self::RequiresElevationUac)
    }
}

/// 探测当前系统上目标安装目录的更新权限形态。
#[must_use]
pub fn detect_install_capability(target_dir: &Path) -> InstallCapability {
    let is_writable = probe_directory_writable(target_dir);
    classify_install_capability(target_dir, is_writable, cfg!(windows))
}

/// 纯逻辑安装能力分类器（便于跨平台单元测试确定性覆盖三类权限边界）。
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

/// 校验路径字符串不包含空字节、ASCII 控制字符、`..` 父级穿越段且未超长。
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

/// 校验目标版本号字段非空、无控制字符、无路径分隔符或穿越段且长度受限。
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

/// 拒绝符号链接或非普通文件目标后执行原子落盘，并在写入前校验体积硬上限。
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

/// 以有界大小且不跟随符号链接的方式读取普通 UTF-8 文件（不存在返回 `Ok(None)`）。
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

/// 构造本次更新事务专用的独立回滚备份目录路径（`<updates_dir>/rollback/<ver>-<ts>`）。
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

/// 以有界深度、有界条目数且不跟随符号链接的方式安全删除旧版 `runner-*` 目录树。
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

/// 静默清理历史遗留的临时更新器副本（`updates/tmp/runner-*`，若 `updates/tmp` 为空一并清理）
/// 与旧版本延迟留存的回滚备份目录（`updates/rollback/*` 以及 `<target_dir>/.update-rollback`）。
///
/// 可通过 `keep_backup_dir` 跳过本次即将使用的备份目录；全部清理操作均为尽力而为（best-effort），
/// 严禁跟随符号链接并对残留目录树施加深度与条目数上限，不会阻断正常启动或更新交接，返回成功清理的条目数。
#[must_use]
pub fn cleanup_legacy_updater_artifacts(
    updates_dir: &Path,
    target_dir: Option<&Path>,
    keep_backup_dir: Option<&Path>,
) -> usize {
    let mut cleaned = 0usize;

    // 若 updates_dir 本身是符号链接或非目录，直接跳过，避免穿透到外部目录。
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
            // 符号链接仅移除链接本身，绝不跟随指向目录。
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
        // 若 `updates/tmp` 已为空目录则一并移除（非空时由文件系统拒绝并静默保留）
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

/// 隔离暂存目录中单个待替换文件条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedReplacementEntry {
    /// 相对目标安装目录的规范化 POSIX 路径。
    pub relative_path: String,
    /// 隔离暂存目录内已校验完成的文件绝对路径。
    pub staged_path: PathBuf,
    /// 预期小写十六进制 SHA-256 摘要。
    pub sha256: String,
    /// 类 Unix 平台是否需要可执行权限位。
    pub executable: bool,
}

/// 隔离暂存目录内写入的事务性多文件替换清单（`updates/staging/<version>/manifest.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedTransactionManifest {
    /// 清单版本号（固定为 `1`）。
    pub schema_version: u32,
    /// 目标版本号。
    pub target_version: String,
    /// 待原子替换文件列表。
    pub entries: Vec<StagedReplacementEntry>,
    /// 需要在更新时同步删除的废弃文件相对路径。
    #[serde(default)]
    pub removed_files: Vec<String>,
}

impl StagedTransactionManifest {
    /// 原子写入 `manifest.json` 到指定路径（不跟随符号链接并校验体积上限）。
    pub fn write_to_path(&self, path: &Path) -> UpdaterResult<()> {
        let json = serde_json::to_vec_pretty(self).map_err(|err| {
            UpdaterError::Handoff(format!("failed to serialize staged manifest: {err}"))
        })?;
        write_file_atomic_no_follow(path, &json, MAX_STAGED_MANIFEST_BYTES)
    }
}

/// 落盘于 `updates/pending-update.json` 的延迟重启待应用更新事务。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdateHandoff {
    /// 协议版本号（固定为 `1`）。
    pub schema_version: u32,
    /// 目标版本号。
    pub target_version: String,
    /// 隔离暂存目录（`updates/staging/<version>`）。
    pub staging_dir: PathBuf,
    /// 隔离暂存目录内的 `manifest.json` 路径。
    pub staged_manifest_path: PathBuf,
    /// 最终应用目标安装目录。
    pub target_dir: PathBuf,
    /// 更新完成后重新拉起的宿主主程序路径。
    pub relaunch_exe: PathBuf,
    /// 安装目录中的原始外部更新器可执行文件路径（交接期原地直接拉起）。
    pub updater_binary: PathBuf,
    /// 外部更新器运行日志落盘路径（`updates/updater.log`）。
    pub log_file: PathBuf,
    /// 事务创建 Unix 秒级时间戳。
    pub created_at_unix_secs: u64,
    /// 事务过期 Unix 秒级时间戳。
    pub expires_at_unix_secs: u64,
    /// 是否需要 Windows UAC 提权执行。
    pub requires_elevation: bool,
    /// 传给外部更新器 `--skip-installer-version-sync`（薄启动器自更新时保留游戏安装版本号）。
    #[serde(default)]
    pub skip_installer_version_sync: bool,
}

impl PendingUpdateHandoff {
    /// 返回指定 `updates_dir` 下的 `pending-update.json` 默认路径。
    #[must_use]
    pub fn file_path(updates_dir: &Path) -> PathBuf {
        updates_dir.join(PENDING_HANDOFF_FILE_NAME)
    }

    /// 校验结构化字段语法、路径安全边界与时间戳窗口（不依赖磁盘文件存在性）。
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

    /// 原子落盘 `pending-update.json`（不跟随符号链接并校验字段与体积边界）。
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

    /// 从 `updates_dir` 有界读取并校验 `pending-update.json`（若不存在返回 `Ok(None)`，绝不跟随符号链接）。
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

    /// 删除已交接或失效的 `pending-update.json`（绝不穿越符号链接目录）。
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

    /// 校验待应用事务是否合法、未过期且全部必需产物均以非符号链接形态存在于磁盘。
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

    /// 构造外部更新器标准命令行参数列表。
    ///
    /// 固定格式：
    /// `--wait-pid <pid> --wait-timeout-ms <ms> --manifest <path> --target-dir <dir> --backup-dir <dir> --relaunch <exe> --log-file <log>`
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

/// 外部更新器最终启动计划（直接指向安装目录中的原外部更新器可执行文件与标准参数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterLaunchPlan {
    /// 安装目录中的原始外部更新器可执行文件路径。
    pub updater_binary: PathBuf,
    /// 完整命令行参数列表。
    pub args: Vec<String>,
    /// 是否需要 Windows UAC 提权拉起。
    pub requires_elevation: bool,
}

/// 外部更新器进程启动抽象（默认走操作系统原生拉起，单元测试可注入记录桩避免实际起进程）。
pub trait ProcessLauncher: Send + Sync {
    /// 拉起外部更新器进程并返回可选子进程 PID（UAC `ShellExecuteW` 路径返回 `None`）。
    fn launch(&self, plan: &ExternalUpdaterLaunchPlan) -> UpdaterResult<Option<u32>>;
}

/// 操作系统原生外部更新器启动器。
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
                // 目标外部更新器自身声明了 requireAdministrator 清单时，经 ShellExecuteExW("open") 触发 UAC。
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

    // 安全说明：file_wide 与 params_wide 均为以 NUL 结尾的 UTF-16 缓冲区，在调用期间保持有效。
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

/// 将参数列表转义为 Windows `ShellExecuteW` 参数串（复用 `unbound-updater-core` 统一实现）。
#[must_use]
pub fn format_windows_command_line(args: &[String]) -> String {
    unbound_updater_core::format_windows_command_line(args)
}

/// 构造外部更新器原地启动计划（[`ExternalUpdaterLaunchPlan`]）。
///
/// 本函数直接复用安装目录中的原外部更新器路径与已探测的 [`InstallCapability`]（避免在交接期
/// 向安装目录写删 `.tmp` 探针），静默清理历史 `updates/tmp/runner-*` 与旧延迟回滚备份目录，
/// 并在启动参数中传入 `--backup-dir <updates_dir>/rollback/<ver>-<ts>`。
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

/// 显式执行提交并拉起外部更新器进程（仅在用户点击立即重启或宿主退出临界区调用）。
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

/// 宿主进程退出钩子（`on_exit`）：检测有效 `pending-update.json` 并在退出临界区拉起外部更新器。
///
/// 返回 `Ok(Some(plan))` 表示成功交接外部更新器；`Ok(None)` 表示当前无待应用更新。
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

/// 获取当前系统 Unix 秒级时间戳。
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

        // 仅落盘，绝不拉起进程
        let saved = handoff.persist_atomic(&updates_dir).unwrap();
        assert!(saved.is_file());

        let launched = Arc::new(Mutex::new(Vec::new()));
        let launcher = RecordingLauncher {
            launched: Arc::clone(&launched),
        };
        assert!(launched.lock().unwrap().is_empty());

        // 退出钩子触发后才拉起，直接使用安装目录原更新器且零 runner-* 副本创建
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

        // 传入已知的 RequiresElevationUac，交接期不会再向 target_dir 写入探测文件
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

        // 目标目录内绝不能出现任何 .unbound-updater-write-probe-*.tmp 残留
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

        // 传入 ManagedReadOnly 时应直接阻断原地交接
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

        // 历史 runner-* 与空 updates/tmp 均已清理
        assert!(!legacy_tmp.exists());
        // 旧版延迟备份与跨卷回落备份均已清理
        assert!(!old_rollback.exists());
        assert!(
            !target_dir
                .join(unbound_updater_core::FALLBACK_ROLLBACK_DIR_NAME)
                .exists()
        );

        // 若 updates/tmp 内存在非 runner-* 文件，则仅清理 runner-* 且保留非空目录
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

        // 1. 路径穿越 `..` 必须被拒绝
        let mut traversal = base.clone();
        traversal.target_dir = root.join("app").join("..").join("escape");
        assert!(matches!(
            traversal.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));

        // 2. NUL 字节路径必须被拒绝
        let mut nul_path = base.clone();
        nul_path.log_file = PathBuf::from(format!("{}/bad\0.log", updates_dir.display()));
        assert!(matches!(
            nul_path.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));

        // 3. staged_manifest_path 越出 staging_dir 必须被拒绝
        let mut escaped_manifest = base.clone();
        escaped_manifest.staged_manifest_path = root.join("other-manifest.json");
        assert!(matches!(
            escaped_manifest.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));

        // 4. 倒置或超长 TTL 时间戳必须被拒绝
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

        // 5. 非法启动参数（wait_pid=0 或超限 wait_timeout_ms）必须被拒绝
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

        // 1. 目标 pending-update.json 为符号链接时拒绝原子覆写且不修改外部目标
        let victim_file = root.join("victim.txt");
        fs::write(&victim_file, b"untouched").unwrap();
        let handoff_path = PendingUpdateHandoff::file_path(&updates_dir);
        symlink(&victim_file, &handoff_path).unwrap();

        assert!(matches!(
            handoff.persist_atomic(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));
        assert_eq!(fs::read(&victim_file).unwrap(), b"untouched");

        // 2. load_if_present 同样拒绝符号链接文件
        assert!(matches!(
            PendingUpdateHandoff::load_if_present(&updates_dir),
            Err(UpdaterError::Handoff(_))
        ));
        let _ = fs::remove_file(&handoff_path);

        // 3. 旧版 runner-* 清理绝不跟随目录符号链接删除外部目录内容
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
