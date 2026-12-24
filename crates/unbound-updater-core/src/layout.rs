//! 安装布局策略（[`InstallLayout`]）、跨平台原子替换、失败自动回滚与延迟备份清理。
//!
//! 统一覆盖多类安装形态与文件级增量事务替换：
//! 1. [`InstallLayout::SingleBinary`]：单可执行文件原子替换；
//! 2. [`InstallLayout::DualBinary`]：双可执行文件成对原子替换；
//! 3. [`InstallLayout::BinaryWithAssets`]：可执行文件 + 随附资源目录同版本原子切换；
//! 4. [`InstallLayout::ExternalUpdater`]：桌面端独立更新器进程移交与启动参数契约；
//! 5. [`apply_file_transaction`] / [`apply_file_transaction_with_options`]：支持
//!    「逐文件 SHA-256 预校验 + 独立备份目录保原名移动 + 跨卷同盘回落子目录 + 单文件占锁有界退避重试
//!    + 失败逆序完整回滚 + 成功后延迟保留备份」的防误报原子文件事务引擎。
//!
//! ## 独立备份目录与延迟清理契约
//!
//! - 被替换与被删除的原文件一律按原始相对路径与文件名移入独立备份目录（外部传入的 `backup_dir`），
//!   严禁在目标安装目录内生成 `.old-*` / `.bak-*` 后缀变更或 `.<name>.incoming-*` 临时文件。
//! - 若外部传入的 `backup_dir` 与目标安装目录跨卷导致 `rename` 返回跨设备错误（Unix `EXDEV` /
//!   Windows `ERROR_NOT_SAME_DEVICE`），引擎自动回落到目标安装根目录下的单一隐藏备份子目录
//!   （`.update-rollback/run-<pid>-<seq>/`，内部保持原始相对路径与文件名），确保普通文件与
//!   Windows 运行中更新器自身镜像均满足同卷原子移动与完整回滚。
//! - `staged` 与目标目录同卷时直接原子 `rename` 到位；仅跨卷无法 `rename` 时先复制到目标根目录下
//!   单一隐藏暂存子目录（`.update-staging/run-<pid>-<seq>/`，保持原文件名）再原子 `rename`。
//! - 事务失败时立即逆序完整回滚；事务提交成功后默认不立即批量删除备份文件，由调用方在下次启动或
//!   下次更新前通过 [`cleanup_stale_backup_dirs`] / [`cleanup_rollback_backups`] 延迟清理。

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::error::{UpdateError, UpdateResult};

/// 跨卷回落时在目标安装根目录下使用的单一隐藏备份目录名。
pub const FALLBACK_ROLLBACK_DIR_NAME: &str = ".update-rollback";
/// 暂存文件与目标目录跨卷时使用的单一隐藏暂存目录名。
pub const CROSS_DEVICE_STAGING_DIR_NAME: &str = ".update-staging";
/// 默认单文件 `rename` 遇占锁时的最大重试次数。
pub const DEFAULT_TX_LOCK_RETRY_COUNT: u32 = 5;
/// 默认单文件 `rename` 遇占锁时的初始退避间隔（毫秒）。
pub const DEFAULT_TX_LOCK_RETRY_INTERVAL_MS: u64 = 50;
/// 单次原子文件事务允许处理的替换与删除文件总数硬上限。
pub const MAX_TRANSACTION_FILES: usize = 16_384;
/// 目录复制与目录树清理允许的最大递归层级深度。
pub const MAX_DIR_TRAVERSAL_DEPTH: usize = 64;
/// 跨设备流式复制与 SHA-256 流式校验使用的固定缓冲区大小（64 KiB）。
pub const STREAM_IO_BUFFER_BYTES: usize = 64 * 1024;

const MAX_COPY_DIR_FILES: usize = 65_536;

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 当前编译目标对应的预编译发布资产坐标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformTarget {
    /// 操作系统标识（`windows` / `linux` / `macos`）。
    pub os: &'static str,
    /// CPU 架构标识（`x86_64` / `arm64`）。
    pub arch: &'static str,
    /// 默认归档扩展名（Windows 为 `zip`，其余为 `tar.gz`）。
    pub archive_ext: &'static str,
    /// 可执行文件扩展名（Windows 为 `.exe`，其余为空串）。
    pub binary_ext: &'static str,
}

impl PlatformTarget {
    /// 探测当前编译目标对应的发布平台坐标。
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

    /// 按统一发布命名契约拼装压缩包资产名（`<prefix>-<os>-<arch>.<archive_ext>`）。
    #[must_use]
    pub fn asset_name(&self, prefix: &str) -> String {
        format!("{prefix}-{}-{}.{}", self.os, self.arch, self.archive_ext)
    }

    /// 为逻辑二进制名称补齐平台扩展名（Windows 自动追加 `.exe`）。
    #[must_use]
    pub fn binary_name(&self, stem: &str) -> String {
        format!("{stem}{}", self.binary_ext)
    }
}

/// 桌面端独立外部更新器的移交规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterSpec {
    /// 独立更新器可执行文件路径。
    pub updater_binary: PathBuf,
    /// 待更新应用安装根目录。
    pub target_dir: PathBuf,
    /// 更新完成后需要重新拉起的主程序路径。
    pub relaunch_exe: PathBuf,
    /// 需要外部更新器等待退出的宿主进程 PID。
    pub wait_pid: u32,
    /// 暂存已校验更新包的目录（缺省位于 `target_dir/.pengj-updater-handoff`）。
    pub staging_dir: Option<PathBuf>,
    /// 附加透传给外部更新器的自定义命令行参数。
    pub extra_args: Vec<String>,
}

/// 外部更新器移交就绪后的启动契约结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterHandoff {
    /// 独立更新器可执行文件路径。
    pub updater_binary: PathBuf,
    /// 已通过 SHA-256 校验并落盘的更新包路径。
    pub package_path: PathBuf,
    /// 待替换的安装根目录。
    pub target_dir: PathBuf,
    /// 更新完成后重拉的主程序路径。
    pub relaunch_exe: PathBuf,
    /// 已校验的小写 SHA-256 摘要（若关闭校验则为空串）。
    pub expected_sha256: String,
    /// 构造完成的标准化命令行参数序列。
    pub args: Vec<String>,
}

impl ExternalUpdaterHandoff {
    /// 构造标准外部更新器命令行参数序列。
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

    /// 以独立子进程方式拉起外部更新器，返回子进程 PID（Windows 下遇 `ERROR_ELEVATION_REQUIRED` 自动回退 `ShellExecuteExW("open")`）。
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

/// 四种统一安装布局策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallLayout {
    /// 单可执行文件原子替换。
    SingleBinary {
        /// 安装目录。
        install_dir: PathBuf,
        /// 目标可执行文件名（含平台扩展名）。
        binary_name: String,
        /// 压缩包内部可选顶层子目录名；未命中时自动回退扁平根。
        bundle_subdir: Option<String>,
        /// 资产是否为未打包的裸二进制文件（`true` 时跳过解压直接原子替换）。
        raw_binary_asset: bool,
    },
    /// 双可执行文件成对原子替换。
    DualBinary {
        /// 安装目录。
        install_dir: PathBuf,
        /// 主可执行文件名。
        primary_binary: String,
        /// 副可执行文件名。
        secondary_binary: String,
        /// 压缩包内部可选顶层子目录名。
        bundle_subdir: Option<String>,
    },
    /// 可执行文件与随附资源目录同版本原子切换。
    BinaryWithAssets {
        /// 安装根目录。
        install_root: PathBuf,
        /// 二进制相对于 `install_root` 的安装路径。
        binary_rel_path: PathBuf,
        /// 压缩包内可执行文件名。
        binary_name: String,
        /// 随附资源目录名，同时用于定位包内源目录与目标目录。
        assets_dir_name: String,
        /// 压缩包内部可选顶层子目录名。
        bundle_subdir: Option<String>,
    },
    /// 桌面端独立外部更新器移交模式。
    ExternalUpdater(ExternalUpdaterSpec),
}

/// 增量文件事务中的单条覆盖/新增条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReplacement {
    /// 已准备就绪的暂存源文件路径。
    pub staged: PathBuf,
    /// 目标应用目录内的落盘文件路径。
    pub dest: PathBuf,
    /// 可选预期目标 SHA-256（提供时将在动盘前严格预校验）。
    pub expected_sha256: Option<String>,
    /// 是否在 Unix 下赋予可执行权限（`0o755`）。
    pub executable: bool,
}

/// 原子文件事务执行选项（独立备份目录、目标根目录、单文件占锁重试与延迟清理策略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTransactionOptions {
    /// 外部传入的独立备份目录；未提供或与目标目录跨卷时自动回落至目标根目录下
    /// `.update-rollback/run-<pid>-<seq>/`。
    pub backup_dir: Option<PathBuf>,
    /// 目标安装根目录（用于保持备份目录内原始相对路径与定位跨卷回落目录）；
    /// 未提供时自动从所有目标路径的公共父目录推导。
    pub target_root: Option<PathBuf>,
    /// 单文件 `rename` 遇占锁竞争时的最大退避重试次数。
    pub lock_retry_count: u32,
    /// 单文件 `rename` 遇占锁竞争时的初始退避间隔（毫秒，按有界线性倍数递增）。
    pub lock_retry_interval_ms: u64,
    /// 事务提交成功后是否立即删除本次备份目录；默认 `false`（延迟清理，避免同秒批量删原文件）。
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
    /// 指定外部独立备份目录。
    #[must_use]
    pub fn with_backup_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.backup_dir = Some(dir.into());
        self
    }

    /// 指定目标安装根目录。
    #[must_use]
    pub fn with_target_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.target_root = Some(dir.into());
        self
    }

    /// 配置单文件占锁重试次数与初始间隔（毫秒）。
    #[must_use]
    pub const fn with_lock_retry(mut self, retry_count: u32, retry_interval_ms: u64) -> Self {
        self.lock_retry_count = retry_count;
        self.lock_retry_interval_ms = retry_interval_ms;
        self
    }

    /// 设置事务提交成功后是否立即清理备份目录。
    #[must_use]
    pub const fn with_cleanup_backup_on_commit(mut self, cleanup: bool) -> Self {
        self.cleanup_backup_on_commit = cleanup;
        self
    }
}

/// 原子文件事务执行成功后的落盘、删除与备份汇总。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicTransactionResult {
    /// 已成功替换或新增落盘的目标路径列表。
    pub replaced_paths: Vec<PathBuf>,
    /// 已成功事务性删除的目标路径列表。
    pub removed_paths: Vec<PathBuf>,
    /// 本次事务实际存放被替换/被删除原文件的备份目录（无旧文件需备份时为 `None`）。
    pub backup_dir: Option<PathBuf>,
    /// 本次事务执行期间因单文件占锁竞争实际发生的重试次数。
    pub lock_retries: u32,
}

/// 事务性替换条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapKind {
    /// 可执行文件（Unix 下自动赋予 `0o755` 权限）。
    Executable,
    /// 普通数据文件。
    RegularFile,
    /// 整个目录树。
    Directory,
}

/// 待原子落盘的单条替换计划。
#[derive(Debug, Clone)]
pub(crate) struct SwapEntry {
    pub(crate) staged: PathBuf,
    pub(crate) dest: PathBuf,
    pub(crate) kind: SwapKind,
}

/// 事务引擎底层文件重命名与休眠接缝（便于确定性模拟跨卷 `EXDEV` 与单文件占锁重试）。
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

/// 已提交的事务操作记录（用于后续步骤失败时按精确逆序回滚）。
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

/// 在同一原子事务中执行「逐文件 SHA-256 预校验 + 覆盖/新增文件 + 删除 `removals`」；
/// 任意一步失败时将此前全部已替换与已删除文件从备份目录精确逆序回滚，不留半成品。
///
/// 成功后默认延迟保留备份目录（由下次启动或下次更新清理），不在目标目录生成 `.old-*` / `.bak-*`
/// 或 `.<name>.incoming-*` 文件。
pub fn apply_file_transaction(
    replacements: &[FileReplacement],
    removals: &[PathBuf],
) -> UpdateResult<AtomicTransactionResult> {
    apply_file_transaction_with_options(replacements, removals, &FileTransactionOptions::default())
}

/// 使用显式 [`FileTransactionOptions`]（独立备份目录、目标根目录、占锁重试与延迟清理策略）
/// 执行原子文件事务替换与删除。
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

    // 第一阶段：动盘前完成全部暂存文件的存在性与目标 SHA-256 固定缓冲流式预校验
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

/// 单包原子替换并在落盘后复检目标文件 SHA-256；任一步骤失败均自动从独立备份目录回滚。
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

/// 事务性执行一组文件/目录原子替换；任意一步失败时自动逆序回滚此前所有已替换目标。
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

/// 判断 I/O 错误是否表示跨卷 / 跨设备移动失败（Unix `EXDEV` / Windows `ERROR_NOT_SAME_DEVICE`）。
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

/// 判断 I/O 错误是否表示瞬时文件占锁竞争（`PermissionDenied` / Windows 共享冲突或锁定冲突）。
pub(crate) fn is_lock_contention_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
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

    /// 将目标路径移入独立备份目录（保持原始相对路径与文件名）；若外部备份目录跨卷则自动回落至同卷隐藏子目录。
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
                    // 外部备份目录与目标目录跨卷，自动切换至目标根目录下同卷隐藏备份子目录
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

    // 第二阶段：依次提交覆盖与新增条目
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

    // 第三阶段：依次将待删除文件移入独立备份目录（支持后续步骤失败时完整恢复）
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

    // 清理跨卷临时中转目录（仅跨卷复制场景才会创建）
    cleanup_cross_dev_staging(&target_root, cross_dev_staging_run.as_deref());

    // 第四阶段：默认延迟保留备份目录；仅在显式开启 `cleanup_backup_on_commit` 时立即清理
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

/// 将 `staged` 原子落盘至 `dest`：同卷直接 `rename` 到位（零 `.incoming-*` 临时文件）；
/// 跨卷时先复制到目标根目录下单一隐藏暂存子目录（保持原文件名）再原子 `rename`。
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

/// 对单次 `rename` 执行有界退避重试（仅在遇占锁竞争时重试，跨卷或其他错误立即返回）。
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

/// 在 `container_root` 下按 `dest` 相对 `target_root` 的原始相对路径与文件名构造目标路径。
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

/// 从事务目标路径集合推导公共安装根目录。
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

/// 使用固定缓冲区流式复制单个文件（降低大二进制跨卷更新时的峰值内存占用）。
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

/// 有界深度与文件数上限的目录树复制（显式栈遍历并跳过符号链接，复用固定 I/O 缓冲区）。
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

/// 有界递归深度的目录树删除（不跟随符号链接，使用显式栈避免栈溢出）。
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

/// 零第三方依赖的增量流式 FIPS 180-4 SHA-256 哈希器（仅占常数级内存）。
struct StreamingSha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl StreamingSha256 {
    const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                Self::compress_block(&mut self.state, &self.block);
                self.block_len = 0;
            }
        }

        let (chunks, rest) = data.as_chunks::<64>();
        for chunk in chunks {
            Self::compress_block(&mut self.state, chunk);
        }

        if !rest.is_empty() {
            self.block[..rest.len()].copy_from_slice(rest);
            self.block_len = rest.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";

        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            Self::compress_block(&mut self.state, &self.block);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress_block(&mut self.state, &self.block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            for shift in (0..8).rev() {
                let nibble = ((word >> (shift * 4)) & 0x0f) as usize;
                out.push(HEX[nibble] as char);
            }
        }
        out
    }

    fn compress_block(h: &mut [u32; 8], chunk: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a_2f98,
            0x7137_4491,
            0xb5c0_fbcf,
            0xe9b5_dba5,
            0x3956_c25b,
            0x59f1_11f1,
            0x923f_82a4,
            0xab1c_5ed5,
            0xd807_aa98,
            0x1283_5b01,
            0x2431_85be,
            0x550c_7dc3,
            0x72be_5d74,
            0x80de_b1fe,
            0x9bdc_06a7,
            0xc19b_f174,
            0xe49b_69c1,
            0xefbe_4786,
            0x0fc1_9dc6,
            0x240c_a1cc,
            0x2de9_2c6f,
            0x4a74_84aa,
            0x5cb0_a9dc,
            0x76f9_88da,
            0x983e_5152,
            0xa831_c66d,
            0xb003_27c8,
            0xbf59_7fc7,
            0xc6e0_0bf3,
            0xd5a7_9147,
            0x06ca_6351,
            0x1429_2967,
            0x27b7_0a85,
            0x2e1b_2138,
            0x4d2c_6dfc,
            0x5338_0d13,
            0x650a_7354,
            0x766a_0abb,
            0x81c2_c92e,
            0x9272_2c85,
            0xa2bf_e8a1,
            0xa81a_664b,
            0xc24b_8b70,
            0xc76c_51a3,
            0xd192_e819,
            0xd699_0624,
            0xf40e_3585,
            0x106a_a070,
            0x19a4_c116,
            0x1e37_6c08,
            0x2748_774c,
            0x34b0_bcb5,
            0x391c_0cb3,
            0x4ed8_aa4a,
            0x5b9c_ca4f,
            0x682e_6ff3,
            0x748f_82ee,
            0x78a5_636f,
            0x84c8_7814,
            0x8cc7_0208,
            0x90be_fffa,
            0xa450_6ceb,
            0xbef9_a3f7,
            0xc671_78f2,
        ];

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

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
}

/// 使用固定缓冲区流式计算本地文件 SHA-256 并与预期摘要比对（零全量读入内存）。
pub(crate) fn verify_file_sha256_streaming(
    asset_path: &Path,
    file_path: &Path,
    expected_hex: &str,
) -> UpdateResult<String> {
    let mut buf = vec![0u8; STREAM_IO_BUFFER_BYTES];
    verify_file_sha256_streaming_with_buf(asset_path, file_path, expected_hex, &mut buf)
}

/// 复用调用方提供的固定缓冲区流式校验本地文件 SHA-256（批量校验时仅分配一次缓冲）。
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

/// 逆序回滚所有已提交的替换与删除条目。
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

/// 清理指定目录下由历史旧版更新遗留的 `.old` / `.old-*` / `.bak-*` / `.<name>.incoming-*`
/// 残留文件或目录，返回成功清理的条目数量。
///
/// 在 Windows 上，正在运行中的旧可执行文件可能暂时无法删除；清理失败会被安全忽略，留待下次启动重试。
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

/// 清理目标安装根目录下由延迟保留或跨卷回落产生的历史备份子目录（`.update-rollback/*` 与
/// `.update-staging/*`），并在目录清空后移除空父目录，返回成功清理的运行批次数量。
///
/// 在 Windows 上若某个历史备份仍被进程占用，清理错误会被安全忽略，留待下次启动或更新重试。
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

/// 清理专用备份父目录（如 `updates/rollback/`）下的历史备份子目录或残留条目，
/// 可通过 `keep_dir` 跳过当前正在使用的备份目录，返回成功清理的条目数量。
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

/// 在解压目录中定位指定文件（优先匹配可选顶层子目录，未命中则回退扁平根）。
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

/// 在解压目录中定位指定子目录（优先匹配可选顶层子目录，未命中则回退扁平根）。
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
        /// 任意目标路径落在这些前缀下时返回跨卷错误。
        cross_device_dest_prefixes: Vec<PathBuf>,
        /// 任意源路径落在这些前缀下时返回跨卷错误。
        cross_device_src_prefixes: Vec<PathBuf>,
        /// 按源路径记录剩余需要返回的占锁错误次数（`u32::MAX` 表示持续占锁）。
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

        // 延迟清理验证：提交后备份仍在，调用 cleanup_rollback_backups 后被清除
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

        // 1. 瞬时占锁：file_a 遇 2 次占锁后成功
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

        // 2. 持续占锁：第二文件耗尽重试后，第一文件完整逆序回滚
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
