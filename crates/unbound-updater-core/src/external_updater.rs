//! 零第三方依赖的通用外部更新器执行体。
//!
//! 本模块基于 Rust 标准库（`std`）提供桌面应用延迟重启更新交接的完整执行实现，
//! 使下游宿主仅需极简薄入口二进制即可复用以下能力：
//! - 延迟重启交接命令行协议解析与参数校验（含独立备份目录 `--backup-dir`）；
//! - 跨平台宿主进程退出轮询（Windows `OpenProcess`/`GetExitCodeProcess`、Unix 存活与僵尸态探测）；
//! - 多文件暂存事务清单解析（复用内置 JSON 解析器与路径安全校验）及防误报原子事务替换与逆序回滚；
//! - 独立备份目录保原名移动、跨卷同盘回落子目录（`.update-rollback/<run-id>/`）、同卷直移
//!   （零 `.old-*`/`.bak-*`/`.incoming-*`）、单文件 `rename` 占锁有界退避重试与成功后延迟保留备份；
//! - 单包模式同步对齐独立备份目录与替换后 SHA-256 复检回滚兜底；
//! - 结构化日志落盘、Unix 可执行权限恢复与可选新进程拉起。

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(not(windows))]
use std::process::Command;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::archive::{is_safe_relative_path, sanitize_relative_path};
use crate::error::{UpdateError, UpdateResult};
use crate::json::{JsonValue, parse_json};
use crate::layout::{
    FileReplacement, FileTransactionOptions, MAX_TRANSACTION_FILES, STREAM_IO_BUFFER_BYTES,
    TransactionFs, apply_file_transaction_with_fs, apply_single_package_transaction_with_fs,
    cleanup_rollback_backups, verify_file_sha256_streaming, verify_file_sha256_streaming_with_buf,
};

/// 暂存多文件事务清单协议版本号。
pub const STAGED_MANIFEST_SCHEMA_VERSION: u32 = 1;
/// `unbound-installer` 落在安装根目录下的标准收据文件名。
pub const UNBOUND_INSTALLER_RECEIPT_FILENAME: &str = ".unbound-installer-receipt.json";
/// 等待宿主进程退出的默认超时时间（毫秒，60 秒）。
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 60_000;
/// 单文件 `rename` 遇占锁竞争时的默认最大重试次数。
pub const DEFAULT_LOCK_RETRY_COUNT: u32 = 20;
/// 单文件 `rename` 遇占锁竞争时的默认初始退避间隔（毫秒）。
pub const DEFAULT_LOCK_RETRY_INTERVAL_MS: u64 = 250;
/// 暂存事务清单 JSON 文本允许的最大字节数（8 MiB）。
pub const MAX_STAGED_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
/// 暂存事务清单允许的最大待替换文件条目数。
pub const MAX_STAGED_MANIFEST_ENTRIES: usize = 16_384;
/// 暂存事务清单允许的最大待删除文件条目数。
pub const MAX_STAGED_MANIFEST_REMOVED_FILES: usize = 16_384;
/// 暂存事务清单中单条路径允许的最大字节长度。
pub const MAX_STAGED_PATH_BYTES: usize = 4_096;
/// 暂存事务清单中单条路径允许的最大目录层级深度。
pub const MAX_STAGED_PATH_DEPTH: usize = 64;

const MAX_TARGET_VERSION_BYTES: usize = 256;
const MAX_INSTALLER_RECEIPT_BYTES: usize = 4 * 1024 * 1024;
const PID_POLL_INTERVAL_MS: u64 = 50;

static RECEIPT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 外部更新器薄入口配置项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterOptions {
    /// 外部更新器展示名称（用于帮助文本、版本输出与日志头）。
    pub app_name: String,
    /// 外部更新器版本号（通常传入 `env!("CARGO_PKG_VERSION")`）。
    pub app_version: String,
    /// 未指定 `--wait-timeout-ms` 时的默认等待超时（毫秒）。
    pub default_wait_timeout_ms: u64,
    /// 未指定 `--lock-retry-count` 时的默认单文件占锁重试次数。
    pub default_lock_retry_count: u32,
    /// 未指定 `--lock-retry-interval-ms` 时的默认单文件占锁初始退避间隔（毫秒）。
    pub default_lock_retry_interval_ms: u64,
}

impl Default for ExternalUpdaterOptions {
    fn default() -> Self {
        Self {
            app_name: String::from("pengj-external-updater"),
            app_version: String::from(env!("CARGO_PKG_VERSION")),
            default_wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
            default_lock_retry_count: DEFAULT_LOCK_RETRY_COUNT,
            default_lock_retry_interval_ms: DEFAULT_LOCK_RETRY_INTERVAL_MS,
        }
    }
}

impl ExternalUpdaterOptions {
    /// 使用应用名与版本号创建外部更新器默认配置。
    #[must_use]
    pub fn new(app_name: impl Into<String>, app_version: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            app_version: app_version.into(),
            ..Self::default()
        }
    }

    /// 覆盖默认单文件占锁重试策略。
    #[must_use]
    pub const fn with_lock_retry(mut self, retry_count: u32, retry_interval_ms: u64) -> Self {
        self.default_lock_retry_count = retry_count;
        self.default_lock_retry_interval_ms = retry_interval_ms;
        self
    }
}

/// 隔离暂存目录中单条待替换文件记录（与延迟交接协议 `manifest.json` 严格对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedReplacementEntry {
    /// 相对目标安装目录的规范化 POSIX 路径。
    pub relative_path: String,
    /// 暂存文件绝对路径（或相对 `manifest.json` 所在目录的路径）。
    pub staged_path: PathBuf,
    /// 预期 64 位小写十六进制 SHA-256 摘要。
    pub sha256: String,
    /// Unix 平台是否需要赋予可执行权限位（`0o755`）。
    pub executable: bool,
}

/// 隔离暂存目录内的多文件原子替换事务清单（`manifest.json`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedTransactionManifest {
    /// 协议版本号（固定为 [`STAGED_MANIFEST_SCHEMA_VERSION`]）。
    pub schema_version: u32,
    /// 目标版本号。
    pub target_version: String,
    /// 待原子覆盖或新增的文件条目列表。
    pub entries: Vec<StagedReplacementEntry>,
    /// 需要在同一事务中同步删除的废弃文件相对路径列表。
    pub removed_files: Vec<String>,
}

impl StagedTransactionManifest {
    /// 从磁盘读取并解析暂存事务清单 JSON（受 [`MAX_STAGED_MANIFEST_BYTES`] 硬上限保护）。
    pub fn from_file(path: &Path) -> UpdateResult<Self> {
        let raw = read_bounded_utf8_file(path, MAX_STAGED_MANIFEST_BYTES).map_err(|err| {
            UpdateError::InvalidManifest(format!(
                "failed to read staged manifest `{}`: {err}",
                path.display()
            ))
        })?;
        parse_staged_manifest(&raw)
    }

    /// 将暂存事务清单序列化为格式化 JSON 文本。
    #[must_use]
    pub fn to_json_string(&self) -> String {
        let entries = self
            .entries
            .iter()
            .map(|entry| {
                JsonValue::Object(vec![
                    (
                        String::from("relative_path"),
                        JsonValue::String(entry.relative_path.clone()),
                    ),
                    (
                        String::from("staged_path"),
                        JsonValue::String(entry.staged_path.to_string_lossy().into_owned()),
                    ),
                    (
                        String::from("sha256"),
                        JsonValue::String(entry.sha256.to_ascii_lowercase()),
                    ),
                    (
                        String::from("executable"),
                        JsonValue::Bool(entry.executable),
                    ),
                ])
            })
            .collect();

        let removed = self
            .removed_files
            .iter()
            .map(|path| JsonValue::String(path.clone()))
            .collect();

        let root = JsonValue::Object(vec![
            (
                String::from("schema_version"),
                JsonValue::Uint(u64::from(self.schema_version)),
            ),
            (
                String::from("target_version"),
                JsonValue::String(self.target_version.clone()),
            ),
            (String::from("entries"), JsonValue::Array(entries)),
            (String::from("removed_files"), JsonValue::Array(removed)),
        ]);
        root.to_pretty_string()
    }
}

/// 解析并校验暂存事务清单 JSON 文本。
pub fn parse_staged_manifest(raw: &str) -> UpdateResult<StagedTransactionManifest> {
    if raw.len() > MAX_STAGED_MANIFEST_BYTES {
        return Err(UpdateError::InvalidManifest(format!(
            "staged manifest size {} bytes exceeds limit {MAX_STAGED_MANIFEST_BYTES} bytes",
            raw.len()
        )));
    }

    let parsed = parse_json(raw).map_err(|err| {
        UpdateError::InvalidManifest(format!("malformed staged manifest JSON: {err}"))
    })?;
    let root = parsed
        .as_object_map()
        .map_err(|err| UpdateError::InvalidManifest(format!("staged manifest root: {err}")))?;

    let schema_u64 = root
        .get("schema_version")
        .ok_or_else(|| UpdateError::InvalidManifest(String::from("missing `schema_version`")))?
        .as_u64()
        .map_err(|err| UpdateError::InvalidManifest(format!("`schema_version`: {err}")))?;
    let schema_version = u32::try_from(schema_u64).map_err(|_| {
        UpdateError::InvalidManifest(format!("invalid `schema_version`: {schema_u64}"))
    })?;
    if schema_version != STAGED_MANIFEST_SCHEMA_VERSION {
        return Err(UpdateError::InvalidManifest(format!(
            "unsupported staged manifest schema_version: {schema_version}"
        )));
    }

    let target_version = root
        .get("target_version")
        .ok_or_else(|| UpdateError::InvalidManifest(String::from("missing `target_version`")))?
        .as_str()
        .map_err(|err| UpdateError::InvalidManifest(format!("`target_version`: {err}")))?
        .trim()
        .to_string();
    if target_version.is_empty() {
        return Err(UpdateError::InvalidManifest(String::from(
            "`target_version` must not be empty",
        )));
    }
    if target_version.len() > MAX_TARGET_VERSION_BYTES
        || target_version.chars().any(char::is_control)
    {
        return Err(UpdateError::InvalidManifest(String::from(
            "`target_version` is invalid or exceeds maximum length",
        )));
    }

    let entries_raw = root
        .get("entries")
        .ok_or_else(|| UpdateError::InvalidManifest(String::from("missing `entries`")))?
        .as_array()
        .map_err(|err| UpdateError::InvalidManifest(format!("`entries`: {err}")))?;
    if entries_raw.len() > MAX_STAGED_MANIFEST_ENTRIES {
        return Err(UpdateError::InvalidManifest(format!(
            "staged manifest entries count {} exceeds limit {MAX_STAGED_MANIFEST_ENTRIES}",
            entries_raw.len()
        )));
    }

    let removed_raw = match root.get("removed_files") {
        Some(val) => {
            let arr = val
                .as_array()
                .map_err(|err| UpdateError::InvalidManifest(format!("`removed_files`: {err}")))?;
            if arr.len() > MAX_STAGED_MANIFEST_REMOVED_FILES {
                return Err(UpdateError::InvalidManifest(format!(
                    "staged manifest removed_files count {} exceeds limit {MAX_STAGED_MANIFEST_REMOVED_FILES}",
                    arr.len()
                )));
            }
            Some(arr)
        }
        None => None,
    };

    let removed_len = removed_raw.map_or(0, <[JsonValue]>::len);
    let total_ops = entries_raw.len().saturating_add(removed_len);
    if total_ops > MAX_TRANSACTION_FILES {
        return Err(UpdateError::InvalidManifest(format!(
            "staged manifest total operations {total_ops} exceeds limit {MAX_TRANSACTION_FILES}"
        )));
    }

    let mut entries = Vec::with_capacity(entries_raw.len());
    let mut seen_entry_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for (idx, item) in entries_raw.iter().enumerate() {
        let obj = item
            .as_object_map()
            .map_err(|err| UpdateError::InvalidManifest(format!("`entries[{idx}]`: {err}")))?;
        let relative_raw = obj
            .get("relative_path")
            .ok_or_else(|| {
                UpdateError::InvalidManifest(format!("missing `entries[{idx}].relative_path`"))
            })?
            .as_str()
            .map_err(|err| {
                UpdateError::InvalidManifest(format!("`entries[{idx}].relative_path`: {err}"))
            })?;
        let normalized_rel = validate_staged_relative_path(relative_raw)?;
        if !seen_entry_paths.insert(normalized_rel) {
            return Err(UpdateError::InvalidManifest(format!(
                "duplicate destination path in manifest: `{relative_raw}`"
            )));
        }

        let staged_raw = obj
            .get("staged_path")
            .ok_or_else(|| {
                UpdateError::InvalidManifest(format!("missing `entries[{idx}].staged_path`"))
            })?
            .as_str()
            .map_err(|err| {
                UpdateError::InvalidManifest(format!("`entries[{idx}].staged_path`: {err}"))
            })?;
        let staged_path = validate_staged_source_path(staged_raw, idx)?;

        let sha256_raw = obj
            .get("sha256")
            .ok_or_else(|| {
                UpdateError::InvalidManifest(format!("missing `entries[{idx}].sha256`"))
            })?
            .as_str()
            .map_err(|err| UpdateError::InvalidManifest(format!("`entries[{idx}].sha256`: {err}")))?
            .trim();
        if !is_valid_sha256_hex(sha256_raw) {
            return Err(UpdateError::InvalidManifest(format!(
                "`entries[{idx}].sha256` must be a 64-character hex string"
            )));
        }

        let executable = match obj.get("executable") {
            Some(val) => val.as_bool().map_err(|err| {
                UpdateError::InvalidManifest(format!("`entries[{idx}].executable`: {err}"))
            })?,
            None => false,
        };

        entries.push(StagedReplacementEntry {
            relative_path: relative_raw.to_string(),
            staged_path,
            sha256: sha256_raw.to_ascii_lowercase(),
            executable,
        });
    }

    let removed_files = match removed_raw {
        Some(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let raw_path = item.as_str().map_err(|err| {
                    UpdateError::InvalidManifest(format!("`removed_files[{idx}]`: {err}"))
                })?;
                let normalized_rel = validate_staged_relative_path(raw_path)?;
                if seen_entry_paths.contains(&normalized_rel) {
                    return Err(UpdateError::InvalidManifest(format!(
                        "path appears in both entries and removed_files: `{raw_path}`"
                    )));
                }
                out.push(raw_path.to_string());
            }
            out
        }
        None => Vec::new(),
    };

    if entries.is_empty() && removed_files.is_empty() {
        return Err(UpdateError::InvalidManifest(String::from(
            "staged manifest must contain at least one entry or removed_files item",
        )));
    }

    Ok(StagedTransactionManifest {
        schema_version,
        target_version,
        entries,
        removed_files,
    })
}

/// 严格校验暂存清单内的相对目标路径，拦截路径穿越、控制字符、冒号（盘符/ADS）与超深目录。
fn validate_staged_relative_path(raw: &str) -> UpdateResult<PathBuf> {
    if raw.is_empty()
        || raw.len() > MAX_STAGED_PATH_BYTES
        || raw != raw.trim()
        || raw.chars().any(|c| c == '\0' || c.is_control() || c == ':')
        || !is_safe_relative_path(raw)
    {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    }
    let Some(safe) = sanitize_relative_path(Path::new(raw)) else {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    };
    if safe.components().count() > MAX_STAGED_PATH_DEPTH {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    }
    Ok(safe)
}

/// 校验暂存源路径（允许绝对路径或相对 `manifest.json` 目录的安全相对路径，一律拒绝 `..` 与控制字符）。
fn validate_staged_source_path(raw: &str, idx: usize) -> UpdateResult<PathBuf> {
    if raw.trim().is_empty() {
        return Err(UpdateError::InvalidManifest(format!(
            "`entries[{idx}].staged_path` must not be empty"
        )));
    }
    if raw.len() > MAX_STAGED_PATH_BYTES {
        return Err(UpdateError::InvalidManifest(format!(
            "`entries[{idx}].staged_path` exceeds max length {MAX_STAGED_PATH_BYTES} bytes"
        )));
    }
    if raw != raw.trim()
        || raw.chars().any(|c| c == '\0' || c.is_control())
        || raw.split(['/', '\\']).any(|seg| seg == "..")
    {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    }

    let bytes = raw.as_bytes();
    let is_windows_drive_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let is_abs = raw.starts_with('/') || raw.starts_with('\\') || is_windows_drive_abs;

    if is_abs {
        // 绝对路径中除 Windows 盘符冒号外，一律禁止出现额外冒号（拦截 NTFS ADS）
        let rest_after_prefix = if is_windows_drive_abs { &raw[2..] } else { raw };
        if rest_after_prefix.contains(':') {
            return Err(UpdateError::UnsafePath(raw.to_string()));
        }
        let mut depth = 0usize;
        for comp in Path::new(raw).components() {
            match comp {
                Component::ParentDir => return Err(UpdateError::UnsafePath(raw.to_string())),
                Component::Normal(_) => {
                    depth += 1;
                    if depth > MAX_STAGED_PATH_DEPTH {
                        return Err(UpdateError::UnsafePath(raw.to_string()));
                    }
                }
                _ => {}
            }
        }
        return Ok(PathBuf::from(raw));
    }

    validate_staged_relative_path(raw)?;
    Ok(PathBuf::from(raw))
}

/// 以字节硬上限有界读取 UTF-8 文本文件，避免异常大文件触发内存放大。
fn read_bounded_utf8_file(path: &Path, max_bytes: usize) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let meta_len = file.metadata().ok().map(|m| m.len());
    if let Some(len) = meta_len
        && len > max_bytes as u64
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file size {len} bytes exceeds limit {max_bytes} bytes"),
        ));
    }
    let cap = meta_len
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes));
    let mut bytes = Vec::with_capacity(cap);
    let read_limit = (max_bytes as u64).saturating_add(1);
    file.take(read_limit).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file size exceeds limit {max_bytes} bytes"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8: {err}")))
}

/// 外部更新器运行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalUpdateMode {
    /// 多文件暂存事务清单模式（`--manifest`）。
    Manifest,
    /// 单包校验兜底替换模式（`--package`）。
    SinglePackage,
}

/// 解析完成后的外部更新器命令行参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterArgs {
    /// 需要等待退出的宿主进程 PID 列表（支持多次传入 `--wait-pid`）。
    pub wait_pids: Vec<u32>,
    /// 等待宿主进程退出的超时时间（毫秒）。
    pub wait_timeout_ms: u64,
    /// 多文件暂存事务清单路径（`--manifest`）。
    pub manifest: Option<PathBuf>,
    /// 单包兜底文件路径（`--package`）。
    pub package: Option<PathBuf>,
    /// 单包模式预期 SHA-256 摘要（`--expected-sha256`）。
    pub expected_sha256: Option<String>,
    /// 目标安装根目录（`--target-dir`）。
    pub target_dir: PathBuf,
    /// 单包模式可选显式目标文件路径（`--target-file`）。
    pub target_file: Option<PathBuf>,
    /// 单包模式或显式覆盖的目标版本号（`--target-version`，用于同步安装收据与 ARP 版本）。
    pub target_version: Option<String>,
    /// 是否跳过覆盖安装收据 `version` 与 Windows ARP `DisplayVersion`（`--skip-installer-version-sync`，双轨启动器自更新时保留游戏版本号）。
    pub skip_installer_version_sync: bool,
    /// 外部传入的独立备份目录（`--backup-dir`）；跨卷或未指定时自动回落至目标根目录下隐藏子目录。
    pub backup_dir: Option<PathBuf>,
    /// 更新完成后重拉的宿主主程序路径（`--relaunch`）。
    pub relaunch: Option<PathBuf>,
    /// 是否禁用自动重拉（`--no-relaunch`）。
    pub no_relaunch: bool,
    /// 运行日志输出文件路径（`--log-file`）。
    pub log_file: Option<PathBuf>,
    /// 单文件 `rename` 遇占锁竞争时的最大退避重试次数（`--lock-retry-count`）。
    pub lock_retry_count: u32,
    /// 单文件 `rename` 遇占锁竞争时的初始退避间隔（毫秒，`--lock-retry-interval-ms`）。
    pub lock_retry_interval_ms: u64,
}

/// 外部更新器单次执行完成后的结构化结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdaterReport {
    /// 实际运行的更新模式。
    pub mode: ExternalUpdateMode,
    /// 目标版本号（多文件清单模式为清单中的 `target_version`，单包模式为 `None`）。
    pub target_version: Option<String>,
    /// 已成功替换或新增落盘的目标文件路径列表。
    pub replaced_paths: Vec<PathBuf>,
    /// 已成功事务性删除的废弃文件路径列表。
    pub removed_paths: Vec<PathBuf>,
    /// 本次事务实际存放延迟保留备份的目录（无旧文件需备份时为 `None`）。
    pub backup_dir: Option<PathBuf>,
    /// 事务执行期间因单文件 `rename` 占锁竞争实际发生的重试次数。
    pub occupancy_retries: u32,
    /// 是否成功拉起新主进程。
    pub relaunched: bool,
    /// 新拉起主进程的可选 PID。
    pub relaunch_pid: Option<u32>,
    /// 实际写入的日志文件路径（若指定了 `--log-file`）。
    pub log_file: Option<PathBuf>,
    /// 是否成功将最新版本号同步回目标目录中的 `.unbound-installer-receipt.json`。
    pub installer_receipt_synced: bool,
    /// 是否成功将最新版本号同步回 Windows ARP 注册表 `DisplayVersion`。
    pub arp_version_synced: bool,
}

/// 外部更新器高层运行时策略接缝。
///
/// 生产环境由 [`SystemExternalUpdaterRuntime`] 实现真实操作系统行为；
/// 集成测试可注入确定性实现，以隔离真实跨进程竞态、跨卷 `EXDEV`、单文件占锁与子进程拉起。
pub trait ExternalUpdaterRuntime {
    /// 探测指定 PID 的进程是否仍处于存活状态。
    fn is_process_alive(&self, pid: u32) -> bool;

    /// 执行单次原子路径重命名（默认直调 [`fs::rename`]；测试可覆写以注入跨卷或占锁错误）。
    fn rename_path(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    /// 休眠指定时长（用于 PID 等待轮询与单文件占锁退避重试）。
    fn sleep(&self, duration: Duration);

    /// 更新完成后拉起目标宿主可执行文件，返回可选子进程 PID。
    fn relaunch(&self, exe: &Path, working_dir: &Path) -> UpdateResult<Option<u32>>;

    /// 更新 Windows ARP 卸载注册表项的 `DisplayVersion`（非 Windows 或未注册时返回 `Ok(false)`）。
    fn update_arp_display_version(
        &self,
        _app_id: &str,
        _per_machine: bool,
        _version: &str,
    ) -> Result<bool, String> {
        Ok(false)
    }
}

/// 操作系统原生外部更新器运行时实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemExternalUpdaterRuntime;

impl ExternalUpdaterRuntime for SystemExternalUpdaterRuntime {
    fn is_process_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        system_is_process_alive(pid)
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn relaunch(&self, exe: &Path, working_dir: &Path) -> UpdateResult<Option<u32>> {
        launch_executable(exe, &[], Some(working_dir))
    }

    fn update_arp_display_version(
        &self,
        app_id: &str,
        per_machine: bool,
        version: &str,
    ) -> Result<bool, String> {
        system_update_arp_display_version(app_id, per_machine, version)
    }
}

struct RuntimeTxFs<'a>(&'a dyn ExternalUpdaterRuntime);

impl TransactionFs for RuntimeTxFs<'_> {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.rename_path(from, to)
    }

    fn sleep(&self, duration: Duration) {
        self.0.sleep(duration);
    }
}

enum ParseOutcome {
    Help(String),
    Version(String),
    Args(Box<ExternalUpdaterArgs>),
}

/// 面向薄入口二进制的顶层 CLI 执行函数。
///
/// 自动读取当前进程命令行参数，执行完整的等待、原子替换、日志落盘与可选重拉流程，
/// 并直接返回标准 [`ExitCode`]。
pub fn run_cli(options: ExternalUpdaterOptions) -> ExitCode {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    match parse_outcome(&raw_args, &options) {
        Ok(ParseOutcome::Help(text)) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Ok(ParseOutcome::Version(text)) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Ok(ParseOutcome::Args(parsed)) => {
            let runtime = SystemExternalUpdaterRuntime;
            match execute_parsed(&parsed, &options, &runtime) {
                Ok(_) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(err) => {
            if let Some(log_path) = extract_log_file_hint(&raw_args) {
                let mut logger = RunLogger::new(Some(log_path));
                logger.error("args", &err.to_string());
            }
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// 使用操作系统原生运行时执行指定命令行参数列表。
pub fn run_with_args(
    args: &[String],
    options: &ExternalUpdaterOptions,
) -> UpdateResult<ExternalUpdaterReport> {
    let runtime = SystemExternalUpdaterRuntime;
    run_with_runtime(args, options, &runtime)
}

/// 通过自定义 [`ExternalUpdaterRuntime`] 接缝执行完整外部更新器协议（供确定性集成测试使用）。
pub fn run_with_runtime(
    args: &[String],
    options: &ExternalUpdaterOptions,
    runtime: &dyn ExternalUpdaterRuntime,
) -> UpdateResult<ExternalUpdaterReport> {
    let parsed = match parse_args(args, options) {
        Ok(parsed) => parsed,
        Err(err) => {
            if let Some(log_path) = extract_log_file_hint(args) {
                let mut logger = RunLogger::new(Some(log_path));
                logger.error("args", &err.to_string());
            }
            return Err(err);
        }
    };
    execute_parsed(&parsed, options, runtime)
}

/// 解析并校验外部更新器命令行参数。
pub fn parse_args(
    args: &[String],
    options: &ExternalUpdaterOptions,
) -> UpdateResult<ExternalUpdaterArgs> {
    match parse_outcome(args, options)? {
        ParseOutcome::Args(parsed) => Ok(*parsed),
        ParseOutcome::Help(_) | ParseOutcome::Version(_) => Err(UpdateError::ExternalUpdater(
            String::from("help/version flag requested instead of update execution"),
        )),
    }
}

fn parse_outcome(args: &[String], options: &ExternalUpdaterOptions) -> UpdateResult<ParseOutcome> {
    let mut wait_pids = Vec::new();
    let mut wait_timeout_ms = options.default_wait_timeout_ms;
    let mut manifest: Option<PathBuf> = None;
    let mut package: Option<PathBuf> = None;
    let mut expected_sha256: Option<String> = None;
    let mut target_dir: Option<PathBuf> = None;
    let mut target_file: Option<PathBuf> = None;
    let mut target_version: Option<String> = None;
    let mut skip_installer_version_sync = false;
    let mut backup_dir: Option<PathBuf> = None;
    let mut relaunch: Option<PathBuf> = None;
    let mut no_relaunch = false;
    let mut log_file: Option<PathBuf> = None;
    let mut lock_retry_count = options.default_lock_retry_count;
    let mut lock_retry_interval_ms = options.default_lock_retry_interval_ms;

    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-h" | "--help" => {
                return Ok(ParseOutcome::Help(format_usage(options)));
            }
            "-V" | "--version" => {
                return Ok(ParseOutcome::Version(format!(
                    "{} {}",
                    options.app_name, options.app_version
                )));
            }
            "--wait-pid" => {
                let val = next_arg_value(args, &mut i, flag)?;
                let pid = val.parse::<u32>().map_err(|_| {
                    UpdateError::ExternalUpdater(format!("invalid --wait-pid value `{val}`"))
                })?;
                if pid > 0 {
                    wait_pids.push(pid);
                }
            }
            "--wait-timeout-ms" => {
                let val = next_arg_value(args, &mut i, flag)?;
                wait_timeout_ms = val.parse::<u64>().map_err(|_| {
                    UpdateError::ExternalUpdater(format!("invalid --wait-timeout-ms value `{val}`"))
                })?;
            }
            "--manifest" => {
                manifest = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--package" => {
                package = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--expected-sha256" => {
                expected_sha256 = Some(
                    next_arg_value(args, &mut i, flag)?
                        .trim()
                        .to_ascii_lowercase(),
                );
            }
            "--target-dir" => {
                target_dir = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--target-file" => {
                target_file = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--target-version" => {
                let raw = next_arg_value(args, &mut i, flag)?.trim().to_owned();
                if raw.is_empty() {
                    return Err(UpdateError::ExternalUpdater(String::from(
                        "--target-version must not be empty",
                    )));
                }
                target_version = Some(raw);
            }
            "--skip-installer-version-sync" => {
                skip_installer_version_sync = true;
            }
            "--backup-dir" => {
                backup_dir = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--relaunch" => {
                relaunch = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--no-relaunch" => {
                no_relaunch = true;
            }
            "--log-file" => {
                log_file = Some(PathBuf::from(next_arg_value(args, &mut i, flag)?));
            }
            "--lock-retry-count" => {
                let val = next_arg_value(args, &mut i, flag)?;
                lock_retry_count = val.parse::<u32>().map_err(|_| {
                    UpdateError::ExternalUpdater(format!(
                        "invalid --lock-retry-count value `{val}`"
                    ))
                })?;
            }
            "--lock-retry-interval-ms" => {
                let val = next_arg_value(args, &mut i, flag)?;
                lock_retry_interval_ms = val.parse::<u64>().map_err(|_| {
                    UpdateError::ExternalUpdater(format!(
                        "invalid --lock-retry-interval-ms value `{val}`"
                    ))
                })?;
            }
            other => {
                return Err(UpdateError::ExternalUpdater(format!(
                    "unknown option `{other}` (run with --help)"
                )));
            }
        }
        i += 1;
    }

    let Some(target_dir) = target_dir else {
        return Err(UpdateError::ExternalUpdater(String::from(
            "missing required option --target-dir",
        )));
    };
    if target_dir.as_os_str().is_empty() {
        return Err(UpdateError::ExternalUpdater(String::from(
            "--target-dir must not be empty",
        )));
    }
    if let Some(ref bdir) = backup_dir {
        if bdir.as_os_str().is_empty() {
            return Err(UpdateError::ExternalUpdater(String::from(
                "--backup-dir must not be empty",
            )));
        }
        if bdir == &target_dir {
            return Err(UpdateError::ExternalUpdater(String::from(
                "--backup-dir must not equal --target-dir",
            )));
        }
    }

    match (&manifest, &package) {
        (Some(_), Some(_)) => {
            return Err(UpdateError::ExternalUpdater(String::from(
                "--manifest and --package are mutually exclusive",
            )));
        }
        (None, None) => {
            return Err(UpdateError::ExternalUpdater(String::from(
                "either --manifest or --package must be specified",
            )));
        }
        (Some(_), None) => {
            if expected_sha256.is_some() {
                return Err(UpdateError::ExternalUpdater(String::from(
                    "--expected-sha256 cannot be combined with --manifest",
                )));
            }
            if target_file.is_some() {
                return Err(UpdateError::ExternalUpdater(String::from(
                    "--target-file cannot be combined with --manifest",
                )));
            }
        }
        (None, Some(_)) => {
            let Some(ref digest) = expected_sha256 else {
                return Err(UpdateError::ExternalUpdater(String::from(
                    "--package requires --expected-sha256",
                )));
            };
            if !is_valid_sha256_hex(digest) {
                return Err(UpdateError::ExternalUpdater(String::from(
                    "--expected-sha256 must be a 64-character hex string",
                )));
            }
        }
    }

    Ok(ParseOutcome::Args(Box::new(ExternalUpdaterArgs {
        wait_pids,
        wait_timeout_ms,
        manifest,
        package,
        expected_sha256,
        target_dir,
        target_file,
        target_version,
        skip_installer_version_sync,
        backup_dir,
        relaunch,
        no_relaunch,
        log_file,
        lock_retry_count,
        lock_retry_interval_ms,
    })))
}

fn next_arg_value<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> UpdateResult<&'a str> {
    let next = *idx + 1;
    let Some(val) = args.get(next) else {
        return Err(UpdateError::ExternalUpdater(format!(
            "missing value for `{flag}`"
        )));
    };
    *idx = next;
    Ok(val.as_str())
}

fn extract_log_file_hint(args: &[String]) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == "--log-file"
            && let Some(val) = args.get(i + 1)
            && !val.trim().is_empty()
        {
            return Some(PathBuf::from(val));
        }
        i += 1;
    }
    None
}

fn format_usage(options: &ExternalUpdaterOptions) -> String {
    format!(
        "\
{name} {ver} - Standalone transactional external updater

USAGE:
    {name} --manifest <PATH> --target-dir <DIR> [OPTIONS]
    {name} --package <PATH> --expected-sha256 <HEX> --target-dir <DIR> [OPTIONS]

OPTIONS:
    --wait-pid <PID>                  Host PID to wait for exit (repeatable)
    --wait-timeout-ms <MS>            Timeout waiting for host exit (default: {wait_ms})
    --manifest <PATH>                 Staged multi-file transaction manifest JSON
    --package <PATH>                  Single staged binary/package path (fallback mode)
    --expected-sha256 <HEX>           Expected 64-char SHA-256 hex digest for --package
    --target-dir <DIR>                Target installation directory
    --target-file <PATH>              Explicit target file path for --package mode
    --target-version <VER>            Target version string for installer metadata sync
    --skip-installer-version-sync     Keep existing installer receipt version and ARP DisplayVersion
    --backup-dir <DIR>                External backup directory for replaced/removed files
    --relaunch <EXE>                  Host executable to relaunch after update
    --no-relaunch                     Disable relaunching after update
    --log-file <PATH>                 Log file path for structured diagnostics
    --lock-retry-count <N>            Per-file rename lock retries (default: {retries})
    --lock-retry-interval-ms <MS>     Initial backoff interval in ms (default: {interval})
    -h, --help                        Print help information
    -V, --version                     Print version information
",
        name = options.app_name,
        ver = options.app_version,
        wait_ms = options.default_wait_timeout_ms,
        retries = options.default_lock_retry_count,
        interval = options.default_lock_retry_interval_ms,
    )
}

fn execute_parsed(
    args: &ExternalUpdaterArgs,
    options: &ExternalUpdaterOptions,
    runtime: &dyn ExternalUpdaterRuntime,
) -> UpdateResult<ExternalUpdaterReport> {
    let mut logger = RunLogger::new(args.log_file.clone());
    let mode = if args.manifest.is_some() {
        ExternalUpdateMode::Manifest
    } else {
        ExternalUpdateMode::SinglePackage
    };
    let mode_label = match mode {
        ExternalUpdateMode::Manifest => "manifest",
        ExternalUpdateMode::SinglePackage => "single-package",
    };

    logger.info(
        "start",
        &format!(
            "external updater started (app={}, version={}, mode={}, target_dir={})",
            options.app_name,
            options.app_version,
            mode_label,
            args.target_dir.display()
        ),
    );

    let outcome = run_pipeline(args, runtime, mode, &mut logger);
    match outcome {
        Ok(report) => {
            logger.info(
                "complete",
                &format!(
                    "update completed (replaced={}, removed={}, retries={}, relaunched={})",
                    report.replaced_paths.len(),
                    report.removed_paths.len(),
                    report.occupancy_retries,
                    report.relaunched
                ),
            );
            Ok(report)
        }
        Err(err) => {
            logger.error("failed", &err.to_string());
            Err(err)
        }
    }
}

struct ApplyOutcome {
    target_version: Option<String>,
    replaced_paths: Vec<PathBuf>,
    removed_paths: Vec<PathBuf>,
    backup_dir: Option<PathBuf>,
    occupancy_retries: u32,
}

fn run_pipeline(
    args: &ExternalUpdaterArgs,
    runtime: &dyn ExternalUpdaterRuntime,
    mode: ExternalUpdateMode,
    logger: &mut RunLogger,
) -> UpdateResult<ExternalUpdaterReport> {
    // 1. 等待所有指定宿主进程退出（超时则安全中止，绝不动盘）
    wait_for_pids(&args.wait_pids, args.wait_timeout_ms, runtime, logger)?;

    // 2. 在开始本次事务前静默清理目标目录下由历史更新延迟保留的回落备份批次
    let cleaned_prior = cleanup_rollback_backups(&args.target_dir);
    if cleaned_prior > 0 {
        logger.info(
            "cleanup",
            &format!("cleaned {cleaned_prior} prior rollback backup batch(es)"),
        );
    }

    // 3. 按模式执行事务替换（单文件 rename 遇占锁时直接做有界退避重试，不再做全量独占预扫）
    let applied = match mode {
        ExternalUpdateMode::Manifest => {
            let manifest_path = args.manifest.as_ref().ok_or_else(|| {
                UpdateError::ExternalUpdater(String::from("missing --manifest path"))
            })?;
            apply_manifest_mode(args, manifest_path, runtime, logger)?
        }
        ExternalUpdateMode::SinglePackage => {
            let package_path = args.package.as_ref().ok_or_else(|| {
                UpdateError::ExternalUpdater(String::from("missing --package path"))
            })?;
            let expected_sha256 = args.expected_sha256.as_deref().ok_or_else(|| {
                UpdateError::ExternalUpdater(String::from("missing --expected-sha256"))
            })?;
            apply_single_package_mode(args, package_path, expected_sha256, runtime, logger)?
        }
    };

    // 4. 尽最大努力同步 unbound-installer 本地收据与 Windows ARP 注册表版本号（非致命）
    let effective_version = applied
        .target_version
        .clone()
        .or_else(|| args.target_version.clone());
    let (installer_receipt_synced, arp_version_synced) = if args.skip_installer_version_sync {
        sync_installer_metadata(
            &args.target_dir,
            None,
            &applied.replaced_paths,
            &applied.removed_paths,
            runtime,
            logger,
        )
    } else {
        match effective_version.as_deref() {
            Some(ver) if !ver.trim().is_empty() => sync_installer_metadata(
                &args.target_dir,
                Some(ver.trim()),
                &applied.replaced_paths,
                &applied.removed_paths,
                runtime,
                logger,
            ),
            _ => (false, false),
        }
    };

    // 5. 可选重拉宿主新主进程
    let (relaunched, relaunch_pid) = maybe_relaunch(args, runtime, logger)?;

    Ok(ExternalUpdaterReport {
        mode,
        target_version: effective_version,
        replaced_paths: applied.replaced_paths,
        removed_paths: applied.removed_paths,
        backup_dir: applied.backup_dir,
        occupancy_retries: applied.occupancy_retries,
        relaunched,
        relaunch_pid,
        log_file: args.log_file.clone(),
        installer_receipt_synced,
        arp_version_synced,
    })
}

fn wait_for_pids(
    pids: &[u32],
    timeout_ms: u64,
    runtime: &dyn ExternalUpdaterRuntime,
    logger: &mut RunLogger,
) -> UpdateResult<()> {
    if pids.is_empty() {
        return Ok(());
    }
    logger.info(
        "wait-pid",
        &format!(
            "waiting for {} process(es) {:?} (timeout_ms={timeout_ms})",
            pids.len(),
            pids
        ),
    );

    let mut waited_ms = 0u64;
    loop {
        let mut any_alive = false;
        for &pid in pids {
            if runtime.is_process_alive(pid) {
                any_alive = true;
            }
        }
        if !any_alive {
            logger.info("wait-pid", "all waited processes exited");
            return Ok(());
        }
        if waited_ms >= timeout_ms {
            let alive: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|&pid| runtime.is_process_alive(pid))
                .collect();
            return Err(UpdateError::ExternalUpdater(format!(
                "timed out after {timeout_ms}ms waiting for process(es) {alive:?} to exit"
            )));
        }
        let step_ms = PID_POLL_INTERVAL_MS.min(timeout_ms - waited_ms);
        runtime.sleep(Duration::from_millis(step_ms));
        waited_ms = waited_ms.saturating_add(step_ms);
    }
}

fn build_tx_options(args: &ExternalUpdaterArgs) -> FileTransactionOptions {
    let mut opts = FileTransactionOptions::default()
        .with_target_root(&args.target_dir)
        .with_lock_retry(args.lock_retry_count, args.lock_retry_interval_ms)
        .with_cleanup_backup_on_commit(false);
    if let Some(ref bdir) = args.backup_dir {
        opts = opts.with_backup_dir(bdir);
    }
    opts
}

fn apply_manifest_mode(
    args: &ExternalUpdaterArgs,
    manifest_path: &Path,
    runtime: &dyn ExternalUpdaterRuntime,
    logger: &mut RunLogger,
) -> UpdateResult<ApplyOutcome> {
    let manifest = StagedTransactionManifest::from_file(manifest_path)?;
    let manifest_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));

    // 路径规范化、重名与重叠预检
    let mut seen_dests: BTreeSet<PathBuf> = BTreeSet::new();
    let mut replacements = Vec::with_capacity(manifest.entries.len());

    for entry in &manifest.entries {
        let Some(safe_rel) = sanitize_relative_path(Path::new(&entry.relative_path)) else {
            return Err(UpdateError::UnsafePath(entry.relative_path.clone()));
        };
        let dest = args.target_dir.join(&safe_rel);
        if !seen_dests.insert(dest.clone()) {
            return Err(UpdateError::InvalidManifest(format!(
                "duplicate destination path in manifest: `{}`",
                entry.relative_path
            )));
        }
        let staged = if entry.staged_path.is_absolute() {
            entry.staged_path.clone()
        } else {
            manifest_dir.join(&entry.staged_path)
        };
        if staged == dest {
            return Err(UpdateError::InvalidManifest(format!(
                "staged_path overlaps destination path: `{}`",
                dest.display()
            )));
        }
        replacements.push(FileReplacement {
            staged,
            dest,
            expected_sha256: Some(entry.sha256.clone()),
            executable: entry.executable,
        });
    }

    let mut removals = Vec::with_capacity(manifest.removed_files.len());
    let mut seen_removals: BTreeSet<PathBuf> = BTreeSet::new();
    for raw_rel in &manifest.removed_files {
        let Some(safe_rel) = sanitize_relative_path(Path::new(raw_rel)) else {
            return Err(UpdateError::UnsafePath(raw_rel.clone()));
        };
        let dest = args.target_dir.join(&safe_rel);
        if seen_dests.contains(&dest) {
            return Err(UpdateError::InvalidManifest(format!(
                "path appears in both entries and removed_files: `{raw_rel}`"
            )));
        }
        if !seen_removals.insert(dest.clone()) {
            continue;
        }
        removals.push(dest);
    }

    // 动盘前先行使用共享固定缓冲区流式完成全部待替换文件的存在性与 SHA-256 校验，
    // 校验通过后清空 expected_sha256 以避免事务层重复全量读取哈希
    let mut hash_buf = vec![0u8; STREAM_IO_BUFFER_BYTES];
    for rep in &mut replacements {
        if !rep.staged.is_file() {
            return Err(UpdateError::MissingArtifact(
                rep.staged.display().to_string(),
            ));
        }
        if let Some(expected) = rep.expected_sha256.take() {
            verify_file_sha256_streaming_with_buf(
                &rep.dest,
                &rep.staged,
                &expected,
                &mut hash_buf,
            )?;
        }
    }

    logger.info(
        "apply",
        &format!(
            "applying manifest transaction (version={}, entries={}, removals={})",
            manifest.target_version,
            replacements.len(),
            removals.len()
        ),
    );
    let tx_opts = build_tx_options(args);
    let tx_fs = RuntimeTxFs(runtime);
    let tx = apply_file_transaction_with_fs(&replacements, &removals, &tx_opts, &tx_fs)?;
    logger.info(
        "apply",
        &format!(
            "manifest transaction committed (replaced={}, removed={}, retries={})",
            tx.replaced_paths.len(),
            tx.removed_paths.len(),
            tx.lock_retries
        ),
    );

    Ok(ApplyOutcome {
        target_version: Some(manifest.target_version),
        replaced_paths: tx.replaced_paths,
        removed_paths: tx.removed_paths,
        backup_dir: tx.backup_dir,
        occupancy_retries: tx.lock_retries,
    })
}

fn apply_single_package_mode(
    args: &ExternalUpdaterArgs,
    package_path: &Path,
    expected_sha256: &str,
    runtime: &dyn ExternalUpdaterRuntime,
    logger: &mut RunLogger,
) -> UpdateResult<ApplyOutcome> {
    if !package_path.is_file() {
        return Err(UpdateError::MissingArtifact(
            package_path.display().to_string(),
        ));
    }

    // 动盘前使用固定缓冲区流式严格校验单包 SHA-256
    verify_file_sha256_streaming(package_path, package_path, expected_sha256)?;

    let target_file = resolve_single_package_target(args, package_path)?;
    if target_file == package_path {
        return Err(UpdateError::ExternalUpdater(format!(
            "package path overlaps target path: `{}`",
            target_file.display()
        )));
    }

    logger.info(
        "apply",
        &format!(
            "applying single-package replacement `{}` -> `{}`",
            package_path.display(),
            target_file.display()
        ),
    );
    let tx_opts = build_tx_options(args);
    let tx_fs = RuntimeTxFs(runtime);
    let tx = apply_single_package_transaction_with_fs(
        package_path,
        &target_file,
        expected_sha256,
        &tx_opts,
        &tx_fs,
    )?;
    logger.info(
        "apply",
        &format!(
            "single-package replacement committed and verified for `{}` (retries={})",
            target_file.display(),
            tx.lock_retries
        ),
    );

    Ok(ApplyOutcome {
        target_version: None,
        replaced_paths: tx.replaced_paths,
        removed_paths: tx.removed_paths,
        backup_dir: tx.backup_dir,
        occupancy_retries: tx.lock_retries,
    })
}

fn resolve_single_package_target(
    args: &ExternalUpdaterArgs,
    package_path: &Path,
) -> UpdateResult<PathBuf> {
    if let Some(explicit) = &args.target_file {
        return resolve_target_path(&args.target_dir, explicit);
    }
    if let Some(relaunch) = &args.relaunch {
        return resolve_target_path(&args.target_dir, relaunch);
    }
    let Some(name) = package_path.file_name() else {
        return Err(UpdateError::ExternalUpdater(format!(
            "cannot infer target file name from package `{}`",
            package_path.display()
        )));
    };
    Ok(args.target_dir.join(name))
}

fn resolve_target_path(target_dir: &Path, raw: &Path) -> UpdateResult<PathBuf> {
    let raw_str = raw.to_string_lossy();
    if raw_str.chars().any(|c| c == '\0' || c.is_control())
        || raw_str.split(['/', '\\']).any(|seg| seg == "..")
    {
        return Err(UpdateError::UnsafePath(raw_str.into_owned()));
    }
    if raw.is_absolute() {
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(UpdateError::UnsafePath(raw_str.into_owned()));
        }
        return Ok(raw.to_path_buf());
    }
    let safe = validate_staged_relative_path(&raw_str)?;
    Ok(target_dir.join(safe))
}

fn maybe_relaunch(
    args: &ExternalUpdaterArgs,
    runtime: &dyn ExternalUpdaterRuntime,
    logger: &mut RunLogger,
) -> UpdateResult<(bool, Option<u32>)> {
    if args.no_relaunch {
        logger.info("relaunch", "skipped relaunch (--no-relaunch)");
        return Ok((false, None));
    }
    let Some(relaunch) = &args.relaunch else {
        logger.info("relaunch", "skipped relaunch (no --relaunch path provided)");
        return Ok((false, None));
    };
    let resolved = resolve_target_path(&args.target_dir, relaunch)?;
    let pid = runtime.relaunch(&resolved, &args.target_dir)?;
    logger.info(
        "relaunch",
        &format!("relaunched `{}` (pid={pid:?})", resolved.display()),
    );
    Ok((true, pid))
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit())
}

struct RunLogger {
    path: Option<PathBuf>,
}

impl RunLogger {
    fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    fn info(&mut self, stage: &str, message: &str) {
        self.write("INFO", stage, message);
    }

    fn warn(&mut self, stage: &str, message: &str) {
        self.write("WARN", stage, message);
    }

    fn error(&mut self, stage: &str, message: &str) {
        self.write("ERROR", stage, message);
    }

    fn write(&mut self, level: &str, stage: &str, message: &str) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "[{ts}] [{level}] [{stage}] {message}");
        }
    }
}

/// 将参数列表按 Win32 `CommandLineToArgvW` 规则转义为 Windows 命令行参数串。
///
/// 正确处理空参数、空格/制表符、内嵌双引号以及引号前连续反斜杠与末尾反斜杠。
#[must_use]
pub fn format_windows_command_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
                return arg.clone();
            }
            let mut out = String::with_capacity(arg.len() + 2);
            out.push('"');
            let mut backslashes = 0usize;
            for ch in arg.chars() {
                match ch {
                    '\\' => backslashes += 1,
                    '"' => {
                        for _ in 0..(backslashes * 2 + 1) {
                            out.push('\\');
                        }
                        out.push('"');
                        backslashes = 0;
                    }
                    _ => {
                        for _ in 0..backslashes {
                            out.push('\\');
                        }
                        backslashes = 0;
                        out.push(ch);
                    }
                }
            }
            for _ in 0..(backslashes * 2) {
                out.push('\\');
            }
            out.push('"');
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 判定 I/O 错误是否为 Windows `ERROR_ELEVATION_REQUIRED (740)`。
#[must_use]
pub(crate) fn is_windows_elevation_required(err: &io::Error) -> bool {
    cfg!(windows) && err.raw_os_error() == Some(740)
}

/// 跨平台独立拉起目标可执行文件，返回可选子进程 PID。
///
/// - **Windows**：通过 `ShellExecuteExW` 以 `"open"` 动词启动，自动交由 Windows Shell
///   处理目标清单中的 `requireAdministrator` UAC 提权并隔离 stdio 句柄，同时附加
///   `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI` 以避免弹窗阻塞并尽可能提取新进程 PID。
/// - **非 Windows**：直接通过 [`Command::new`] 启动子进程并返回其 PID。
pub fn launch_executable(
    exe: &Path,
    args: &[String],
    working_dir: Option<&Path>,
) -> UpdateResult<Option<u32>> {
    #[cfg(windows)]
    {
        windows_shell_execute_open(exe, args, working_dir)
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new(exe);
        cmd.args(args);
        if let Some(dir) = working_dir {
            cmd.current_dir(dir);
        }
        let child = cmd.spawn().map_err(|err| {
            UpdateError::ExternalUpdater(format!("failed to relaunch `{}`: {err}", exe.display()))
        })?;
        Ok(Some(child.id()))
    }
}

#[cfg(windows)]
fn windows_shell_execute_open(
    exe: &Path,
    args: &[String],
    working_dir: Option<&Path>,
) -> UpdateResult<Option<u32>> {
    use core::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;
    const SW_SHOWNORMAL: i32 = 1;

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut c_void,
        h_process: *mut c_void,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(core::mem::size_of::<ShellExecuteInfoW>() == 112);
    #[cfg(target_pointer_width = "32")]
    const _: () = assert!(core::mem::size_of::<ShellExecuteInfoW>() == 60);

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteExW(exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetProcessId(process: *mut c_void) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    let verb_wide: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let file_wide: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let params_wide: Option<Vec<u16>> = if args.is_empty() {
        None
    } else {
        let formatted = format_windows_command_line(args);
        Some(formatted.encode_utf16().chain(std::iter::once(0)).collect())
    };
    let dir_wide: Option<Vec<u16>> = working_dir.map(|dir| {
        dir.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    });

    let mut info = ShellExecuteInfoW {
        cb_size: u32::try_from(core::mem::size_of::<ShellExecuteInfoW>()).unwrap_or(0),
        f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        hwnd: ptr::null_mut(),
        lp_verb: verb_wide.as_ptr(),
        lp_file: file_wide.as_ptr(),
        lp_parameters: params_wide.as_ref().map_or(ptr::null(), Vec::as_ptr),
        lp_directory: dir_wide.as_ref().map_or(ptr::null(), Vec::as_ptr),
        n_show: SW_SHOWNORMAL,
        h_inst_app: ptr::null_mut(),
        lp_id_list: ptr::null_mut(),
        lp_class: ptr::null(),
        hkey_class: ptr::null_mut(),
        dw_hot_key: 0,
        h_icon_or_monitor: ptr::null_mut(),
        h_process: ptr::null_mut(),
    };

    // 安全说明：所有宽字符串缓冲区均以 NUL 结尾并在 ShellExecuteExW 调用期间保持存活；
    // 若返回有效进程句柄，读取 PID 后立即调用 CloseHandle 释放内核对象引用。
    unsafe {
        let ok = ShellExecuteExW(&mut info);
        if ok == 0 {
            let win32_err = GetLastError();
            let hinst_code = info.h_inst_app as isize;
            return Err(UpdateError::ExternalUpdater(format!(
                "failed to relaunch `{}` via ShellExecuteExW(\"open\") (win32_error={win32_err}, hinst={hinst_code})",
                exe.display()
            )));
        }
        let pid = if info.h_process.is_null() {
            None
        } else {
            let raw_pid = GetProcessId(info.h_process);
            CloseHandle(info.h_process);
            (raw_pid != 0).then_some(raw_pid)
        };
        Ok(pid)
    }
}

#[cfg(windows)]
fn system_is_process_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(handle: *mut core::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }

    // 安全说明：调用标准 Win32 kernel32 API 查询指定 PID 退出码并在返回前关闭句柄。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

#[cfg(target_os = "linux")]
fn system_is_process_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    match fs::read_to_string(&stat_path) {
        Ok(content) => {
            // `/proc/<pid>/stat` 格式：`<pid> (<comm>) <state> ...`，从最后一个 `)` 后提取状态字符
            if let Some(rparen) = content.rfind(')') {
                let state = content[rparen + 1..].trim_start().chars().next();
                return !matches!(state, Some('Z' | 'X' | 'x'));
            }
            true
        }
        Err(_) => false,
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn system_is_process_alive(pid: u32) -> bool {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // 安全说明：发送信号 0 仅用于内核级进程存在性探测，不向目标进程投递实际信号。
    let ret = unsafe { kill(raw_pid, 0) };
    if ret == 0 {
        return true;
    }
    matches!(std::io::Error::last_os_error().raw_os_error(), Some(1))
}

#[cfg(not(any(windows, unix)))]
fn system_is_process_alive(_pid: u32) -> bool {
    false
}

/// 规范化路径用于收据 `installed_files` 去重比对（Windows 下忽略分隔符与 ASCII 大小写差异）。
fn normalize_receipt_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        raw.to_ascii_lowercase()
    } else {
        raw
    }
}

/// 将目标版本号与增删文件列表同步回安装根目录的 `.unbound-installer-receipt.json` 及 Windows ARP `DisplayVersion`。
///
/// 便携版安装（无收据文件）时静默返回 `(false, false)`；`target_version` 为 `None` 时仅同步文件增删列表，不覆盖既有版本号与 ARP。
#[must_use]
pub fn sync_installer_receipt(
    target_dir: &Path,
    target_version: Option<&str>,
    replaced_paths: &[PathBuf],
    removed_paths: &[PathBuf],
) -> (bool, bool) {
    let runtime = SystemExternalUpdaterRuntime;
    let mut logger = RunLogger::new(None);
    sync_installer_metadata(
        target_dir,
        target_version,
        replaced_paths,
        removed_paths,
        &runtime,
        &mut logger,
    )
}

/// 在文件事务落盘成功后，尽最大努力同步目标目录中的 `.unbound-installer-receipt.json` 与 Windows ARP 版本号。
///
/// 便携版安装（无收据文件）时静默跳过；任何同步异常仅写告警日志，绝不回滚或失败已完成的二进制替换。
fn sync_installer_metadata(
    target_dir: &Path,
    target_version: Option<&str>,
    replaced_paths: &[PathBuf],
    removed_paths: &[PathBuf],
    runtime: &dyn ExternalUpdaterRuntime,
    logger: &mut RunLogger,
) -> (bool, bool) {
    let receipt_path = target_dir.join(UNBOUND_INSTALLER_RECEIPT_FILENAME);
    if !receipt_path.is_file() {
        return (false, false);
    }

    let raw = match read_bounded_utf8_file(&receipt_path, MAX_INSTALLER_RECEIPT_BYTES) {
        Ok(content) => content,
        Err(err) => {
            logger.warn(
                "installer-sync",
                &format!("failed to read `{}`: {err}", receipt_path.display()),
            );
            return (false, false);
        }
    };

    let mut root = match parse_json(&raw) {
        Ok(val) => val,
        Err(err) => {
            logger.warn(
                "installer-sync",
                &format!("failed to parse `{}`: {err}", receipt_path.display()),
            );
            return (false, false);
        }
    };

    let JsonValue::Object(ref mut entries) = root else {
        logger.warn(
            "installer-sync",
            &format!(
                "receipt `{}` root is not a JSON object",
                receipt_path.display()
            ),
        );
        return (false, false);
    };

    let mut app_id: Option<String> = None;
    let mut per_machine = false;
    let mut arp_registered = false;
    let mut version_updated = false;

    let removed_keys: BTreeSet<String> = removed_paths
        .iter()
        .map(|p| normalize_receipt_path_key(p))
        .collect();

    for (key, value) in entries.iter_mut() {
        match key.as_str() {
            "app_id" => {
                if let JsonValue::String(s) = value
                    && !s.trim().is_empty()
                {
                    app_id = Some(s.trim().to_owned());
                }
            }
            "scope" => {
                if let JsonValue::String(s) = value {
                    per_machine = s.eq_ignore_ascii_case("per_machine");
                }
            }
            "arp_registered" => {
                if let JsonValue::Bool(b) = value {
                    arp_registered = *b;
                }
            }
            "version" => {
                if let Some(ver) = target_version {
                    *value = JsonValue::String(ver.to_owned());
                    version_updated = true;
                }
            }
            "installed_files" => {
                if let JsonValue::Array(items) = value {
                    if !removed_keys.is_empty() {
                        items.retain(|item| match item {
                            JsonValue::String(existing) => !removed_keys
                                .contains(&normalize_receipt_path_key(Path::new(existing))),
                            _ => true,
                        });
                    }
                    let mut existing_keys: BTreeSet<String> = items
                        .iter()
                        .filter_map(|item| match item {
                            JsonValue::String(s) => Some(normalize_receipt_path_key(Path::new(s))),
                            _ => None,
                        })
                        .collect();
                    for replaced in replaced_paths {
                        let key_norm = normalize_receipt_path_key(replaced);
                        if existing_keys.insert(key_norm) {
                            items.push(JsonValue::String(replaced.to_string_lossy().into_owned()));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !version_updated && let Some(ver) = target_version {
        entries.push((String::from("version"), JsonValue::String(ver.to_owned())));
    }

    let serialized = root.to_pretty_string();
    let seq = RECEIPT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = target_dir.join(format!(
        "{UNBOUND_INSTALLER_RECEIPT_FILENAME}.tmp.{}.{seq}",
        std::process::id()
    ));

    let receipt_synced = match fs::write(&tmp_path, serialized.as_bytes())
        .and_then(|()| fs::rename(&tmp_path, &receipt_path))
    {
        Ok(()) => {
            logger.info(
                "installer-sync",
                &format!(
                    "synced `{}` (version={:?})",
                    receipt_path.display(),
                    target_version
                ),
            );
            true
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            logger.warn(
                "installer-sync",
                &format!(
                    "failed to atomically update `{}`: {err}",
                    receipt_path.display()
                ),
            );
            false
        }
    };

    let arp_synced = if arp_registered
        && let Some(ref id) = app_id
        && let Some(ver) = target_version
    {
        match runtime.update_arp_display_version(id, per_machine, ver) {
            Ok(true) => {
                logger.info(
                    "installer-sync",
                    &format!(
                        "synced Windows ARP DisplayVersion for `{id}` (per_machine={per_machine}) to {ver}"
                    ),
                );
                true
            }
            Ok(false) => false,
            Err(err) => {
                logger.warn(
                    "installer-sync",
                    &format!("failed to sync Windows ARP DisplayVersion for `{id}`: {err}"),
                );
                false
            }
        }
    } else {
        false
    };

    (receipt_synced, arp_synced)
}

#[cfg(windows)]
fn system_update_arp_display_version(
    app_id: &str,
    per_machine: bool,
    version: &str,
) -> Result<bool, String> {
    use std::os::windows::ffi::OsStrExt;

    const HKEY_CURRENT_USER: isize = -2_147_483_647;
    const HKEY_LOCAL_MACHINE: isize = -2_147_483_646;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut isize,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    let root = if per_machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    };
    let subkey = format!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{app_id}");
    let subkey_wide: Vec<u16> = std::ffi::OsStr::new(&subkey)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_name_wide: Vec<u16> = std::ffi::OsStr::new("DisplayVersion")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_data_wide: Vec<u16> = std::ffi::OsStr::new(version)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let cb_data = u32::try_from(value_data_wide.len().saturating_mul(2))
        .map_err(|_| String::from("DisplayVersion exceeds u32 byte length"))?;

    // 安全说明：打开已存在的 Windows ARP 卸载注册表键并仅更新 DisplayVersion 字符串值，退出前关闭句柄。
    unsafe {
        let mut hkey: isize = 0;
        let open_status = RegOpenKeyExW(root, subkey_wide.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
        if open_status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if open_status != ERROR_SUCCESS {
            return Err(format!(
                "RegOpenKeyExW failed with win32 error {open_status}"
            ));
        }
        let set_status = RegSetValueExW(
            hkey,
            value_name_wide.as_ptr(),
            0,
            REG_SZ,
            value_data_wide.as_ptr().cast::<u8>(),
            cb_data,
        );
        RegCloseKey(hkey);
        if set_status != ERROR_SUCCESS {
            return Err(format!(
                "RegSetValueExW failed with win32 error {set_status}"
            ));
        }
        Ok(true)
    }
}

#[cfg(not(windows))]
fn system_update_arp_display_version(
    _app_id: &str,
    _per_machine: bool,
    _version: &str,
) -> Result<bool, String> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::sha256_hex;

    static UNIT_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct UnitTempDir(PathBuf);

    impl UnitTempDir {
        fn new(label: &str) -> Self {
            let seq = UNIT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pengj-updater-ext-unit-{label}-{}-{seq}",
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

    impl Drop for UnitTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_sha() -> String {
        sha256_hex(b"sample-payload")
    }

    #[test]
    fn parse_staged_manifest_rejects_oversized_input_and_oversized_file() {
        let huge = " ".repeat(MAX_STAGED_MANIFEST_BYTES + 1);
        let err = parse_staged_manifest(&huge)
            .expect_err("manifest exceeding MAX_STAGED_MANIFEST_BYTES must fail");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));

        let tmp = UnitTempDir::new("oversized-file");
        let file_path = tmp.path().join("manifest.json");
        fs::write(&file_path, huge.as_bytes()).expect("write oversized manifest");
        let file_err = StagedTransactionManifest::from_file(&file_path)
            .expect_err("from_file must reject oversized manifest before parsing");
        assert!(matches!(file_err, UpdateError::InvalidManifest(_)));
    }

    #[test]
    fn parse_staged_manifest_rejects_entry_and_removal_count_overflow() {
        let sha = sample_sha();
        let mut entries = String::new();
        for idx in 0..=MAX_STAGED_MANIFEST_ENTRIES {
            if idx > 0 {
                entries.push(',');
            }
            entries.push_str(&format!(
                r#"{{"relative_path":"f{idx}.bin","staged_path":"s/{idx}.bin","sha256":"{sha}"}}"#
            ));
        }
        // 构造一个紧凑但条目数超限的 JSON（确认体积未超 8 MiB，纯因条目数被拦截）
        let raw_entries_overflow = format!(
            r#"{{"schema_version":1,"target_version":"2.0.0","entries":[{entries}],"removed_files":[]}}"#
        );
        assert!(raw_entries_overflow.len() <= MAX_STAGED_MANIFEST_BYTES);
        let err = parse_staged_manifest(&raw_entries_overflow)
            .expect_err("entries count exceeding limit must fail");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));

        let mut removals = String::new();
        for idx in 0..=MAX_STAGED_MANIFEST_REMOVED_FILES {
            if idx > 0 {
                removals.push(',');
            }
            removals.push_str(&format!(r#""r{idx}.bin""#));
        }
        let raw_removals_overflow = format!(
            r#"{{"schema_version":1,"target_version":"2.0.0","entries":[],"removed_files":[{removals}]}}"#
        );
        assert!(raw_removals_overflow.len() <= MAX_STAGED_MANIFEST_BYTES);
        let rem_err = parse_staged_manifest(&raw_removals_overflow)
            .expect_err("removed_files count exceeding limit must fail");
        assert!(matches!(rem_err, UpdateError::InvalidManifest(_)));
    }

    #[test]
    fn parse_staged_manifest_rejects_unsafe_relative_and_staged_paths() {
        let sha = sample_sha();
        let bad_relative_paths = [
            "../escape.bin",
            r"..\\escape.bin",
            "/etc/passwd",
            r"\\server\\share\\app.exe",
            r"C:\\evil.exe",
            "bin/app.exe:ads",
            "  bin/app.exe",
            r"bin/app\u0000.exe",
            r"bin/app\n.exe",
        ];
        for bad in bad_relative_paths {
            let raw = format!(
                r#"{{"schema_version":1,"target_version":"1.2.3","entries":[{{"relative_path":"{bad}","staged_path":"files/app.bin","sha256":"{sha}"}}],"removed_files":[]}}"#
            );
            let err = parse_staged_manifest(&raw)
                .expect_err(&format!("unsafe relative_path `{bad}` must be rejected"));
            assert!(
                matches!(err, UpdateError::UnsafePath(_)),
                "expected UnsafePath for `{bad}`, got {err:?}"
            );
        }

        let bad_staged_paths = [
            "../outside/app.bin",
            "files/../../outside.bin",
            "/tmp/staging/../../etc/passwd",
            r"C:\\staging\\..\\evil.exe",
            "files/app.bin:stream",
            r"files/app\u0000.bin",
            r"files/app\r.bin",
            "  files/app.bin",
        ];
        for bad in bad_staged_paths {
            let raw = format!(
                r#"{{"schema_version":1,"target_version":"1.2.3","entries":[{{"relative_path":"bin/app.bin","staged_path":"{bad}","sha256":"{sha}"}}],"removed_files":[]}}"#
            );
            let err = parse_staged_manifest(&raw)
                .expect_err(&format!("unsafe staged_path `{bad}` must be rejected"));
            assert!(
                matches!(err, UpdateError::UnsafePath(_)),
                "expected UnsafePath for staged_path `{bad}`, got {err:?}"
            );
        }

        // 超深目录层级拒绝
        let too_deep = (0..=MAX_STAGED_PATH_DEPTH)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join("/");
        let raw_deep = format!(
            r#"{{"schema_version":1,"target_version":"1.2.3","entries":[{{"relative_path":"{too_deep}","staged_path":"files/app.bin","sha256":"{sha}"}}],"removed_files":[]}}"#
        );
        let deep_err = parse_staged_manifest(&raw_deep).expect_err("over-deep path must fail");
        assert!(matches!(deep_err, UpdateError::UnsafePath(_)));
    }

    #[test]
    fn parse_staged_manifest_rejects_duplicates_overlaps_and_invalid_version() {
        let sha = sample_sha();
        let dup_raw = format!(
            r#"{{"schema_version":1,"target_version":"2.0.0","entries":[
                {{"relative_path":"bin/app","staged_path":"files/a.bin","sha256":"{sha}"}},
                {{"relative_path":"./bin/app","staged_path":"files/b.bin","sha256":"{sha}"}}
            ],"removed_files":[]}}"#
        );
        assert!(matches!(
            parse_staged_manifest(&dup_raw),
            Err(UpdateError::InvalidManifest(_))
        ));

        let overlap_raw = format!(
            r#"{{"schema_version":1,"target_version":"2.0.0","entries":[
                {{"relative_path":"bin/app","staged_path":"files/a.bin","sha256":"{sha}"}}
            ],"removed_files":["./bin/app"]}}"#
        );
        assert!(matches!(
            parse_staged_manifest(&overlap_raw),
            Err(UpdateError::InvalidManifest(_))
        ));

        let bad_ver = format!(
            r#"{{"schema_version":1,"target_version":"2.0.0\nmalicious","entries":[
                {{"relative_path":"bin/app","staged_path":"files/a.bin","sha256":"{sha}"}}
            ],"removed_files":[]}}"#
        );
        assert!(matches!(
            parse_staged_manifest(&bad_ver),
            Err(UpdateError::InvalidManifest(_))
        ));
    }

    #[test]
    fn parse_staged_manifest_accepts_valid_relative_and_absolute_staged_paths() {
        let sha = sample_sha();
        let raw = format!(
            r#"{{"schema_version":1,"target_version":"2.1.0","entries":[
                {{"relative_path":"bin/app","staged_path":"files/app.bin","sha256":"{sha}","executable":true}},
                {{"relative_path":"assets/data.bin","staged_path":"/tmp/staging/data.bin","sha256":"{sha}"}}
            ],"removed_files":["legacy/old.dll"]}}"#
        );
        let manifest = parse_staged_manifest(&raw).expect("valid manifest should parse");
        assert_eq!(manifest.entries.len(), 2);
        assert_eq!(manifest.removed_files, vec!["legacy/old.dll"]);
    }
}
