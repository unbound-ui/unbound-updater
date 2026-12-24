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
use std::path::{Path, PathBuf};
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
/// 待应用事务默认有效期（秒，7 天）。
pub const DEFAULT_HANDOFF_TTL_SECS: u64 = 7 * 24 * 60 * 60;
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
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let version_segment = sanitized.trim_matches(|c| matches!(c, '.' | '_'));
    let version_label = if version_segment.is_empty() {
        "unknown"
    } else {
        version_segment
    };
    updates_dir
        .join(ROLLBACK_BACKUP_DIR_NAME)
        .join(format!("{version_label}-{timestamp_unix_secs}"))
}

/// 静默清理历史遗留的临时更新器副本（`updates/tmp/runner-*`，若 `updates/tmp` 为空一并清理）
/// 与旧版本延迟留存的回滚备份目录（`updates/rollback/*` 以及 `<target_dir>/.update-rollback`）。
///
/// 可通过 `keep_backup_dir` 跳过本次即将使用的备份目录；全部清理操作均为尽力而为（best-effort），
/// 不会阻断正常启动或更新交接，返回成功清理的条目数。
#[must_use]
pub fn cleanup_legacy_updater_artifacts(
    updates_dir: &Path,
    target_dir: Option<&Path>,
    keep_backup_dir: Option<&Path>,
) -> usize {
    let mut cleaned = 0usize;

    let legacy_tmp_dir = updates_dir.join(LEGACY_TMP_DIR_NAME);
    if let Ok(entries) = fs::read_dir(&legacy_tmp_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_legacy_runner = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(LEGACY_RUNNER_PREFIX));
            if !is_legacy_runner {
                continue;
            }
            let ok = if path.is_dir() {
                fs::remove_dir_all(&path).is_ok()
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
    cleaned += cleanup_stale_backup_dirs(&rollback_root, keep_backup_dir);
    if keep_backup_dir.is_none() {
        let _ = fs::remove_dir(&rollback_root);
    }

    if let Some(target) = target_dir {
        cleaned += cleanup_rollback_backups(target);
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
    /// 原子写入 `manifest.json` 到指定路径。
    pub fn write_to_path(&self, path: &Path) -> UpdaterResult<()> {
        let json = serde_json::to_string_pretty(self).map_err(|err| {
            UpdaterError::Handoff(format!("failed to serialize staged manifest: {err}"))
        })?;
        write_file_atomic_private(path, json.as_bytes())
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

    /// 原子落盘 `pending-update.json`。
    pub fn persist_atomic(&self, updates_dir: &Path) -> UpdaterResult<PathBuf> {
        let path = Self::file_path(updates_dir);
        let json = serde_json::to_string_pretty(self).map_err(|err| {
            UpdaterError::Handoff(format!("failed to serialize pending handoff: {err}"))
        })?;
        write_file_atomic_private(&path, json.as_bytes())?;
        Ok(path)
    }

    /// 从 `updates_dir` 读取 `pending-update.json`（若不存在返回 `Ok(None)`）。
    pub fn load_if_present(updates_dir: &Path) -> UpdaterResult<Option<Self>> {
        let path = Self::file_path(updates_dir);
        let raw = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(UpdaterError::Io(err)),
        };
        let parsed: Self = serde_json::from_str(&raw).map_err(|err| {
            UpdaterError::Handoff(format!("corrupted pending-update.json: {err}"))
        })?;
        Ok(Some(parsed))
    }

    /// 删除已交接或失效的 `pending-update.json`。
    pub fn remove_if_present(updates_dir: &Path) -> UpdaterResult<()> {
        let path = Self::file_path(updates_dir);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(UpdaterError::Io(err)),
        }
    }

    /// 校验待应用事务是否合法、未过期且全部必需产物均存在于磁盘。
    pub fn validate(&self, now_unix_secs: u64) -> UpdaterResult<()> {
        if self.schema_version != HANDOFF_SCHEMA_VERSION {
            return Err(UpdaterError::Handoff(format!(
                "unsupported pending handoff schema version: {}",
                self.schema_version
            )));
        }
        if now_unix_secs > self.expires_at_unix_secs {
            return Err(UpdaterError::Handoff(String::from(
                "pending update handoff has expired",
            )));
        }
        if !self.staging_dir.is_dir() {
            return Err(UpdaterError::Handoff(format!(
                "staging directory missing: `{}`",
                self.staging_dir.display()
            )));
        }
        if !self.staged_manifest_path.is_file() {
            return Err(UpdaterError::Handoff(format!(
                "staged manifest missing: `{}`",
                self.staged_manifest_path.display()
            )));
        }
        if !self.updater_binary.is_file() {
            return Err(UpdaterError::Handoff(format!(
                "external updater binary missing: `{}`",
                self.updater_binary.display()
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
        let mut args = vec![
            String::from("--wait-pid"),
            wait_pid.to_string(),
            String::from("--wait-timeout-ms"),
            wait_timeout_ms.to_string(),
            String::from("--manifest"),
            self.staged_manifest_path.to_string_lossy().into_owned(),
            String::from("--target-dir"),
            self.target_dir.to_string_lossy().into_owned(),
            String::from("--backup-dir"),
            backup_dir.to_string_lossy().into_owned(),
            String::from("--relaunch"),
            self.relaunch_exe.to_string_lossy().into_owned(),
            String::from("--log-file"),
            self.log_file.to_string_lossy().into_owned(),
        ];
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
}
