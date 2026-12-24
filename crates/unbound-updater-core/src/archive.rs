//! 归档解压抽象（[`ArchiveExtractor`]）、跨平台系统解压实现、路径安全校验与离线测试桩。
//!
//! 默认 [`SystemArchiveExtractor`] 根据归档后缀自动调用系统自带 `tar` / `unzip`（Unix）或
//! PowerShell `Expand-Archive` / `tar.exe`（Windows），保持零第三方压缩库依赖，
//! 并在解压前预检归档条目路径与文件类型、解压后通过 `symlink_metadata` 审计落盘目录树，
//! 严格阻断目录穿越、符号链接逃逸、硬链接与特殊设备节点攻击。

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::error::{UpdateError, UpdateResult};

/// ZIP End of Central Directory 签名（小端 `0x06054b50`）。
const ZIP_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
/// ZIP64 End of Central Directory Locator 签名（小端 `0x07064b50`）。
const ZIP64_EOCD_LOCATOR_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
/// ZIP Central Directory File Header 签名（小端 `0x02014b50`）。
const ZIP_CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
/// ZIP EOCD 最小固定长度（22 字节）与最大注释长度（65535 字节）之和。
const ZIP_EOCD_MAX_SEARCH_BYTES: u64 = 22 + 65_535;
/// ZIP Central Directory 预检上限（32 MiB），防止恶意畸形头触发内存耗尽。
const ZIP_MAX_CD_BYTES: u64 = 32 * 1024 * 1024;
/// 归档预检与落盘审计允许的最大条目数上限，防止超多条目引发内存或句柄耗尽。
const MAX_ARCHIVE_ENTRIES: usize = 65_536;
/// ZIP 预检允许的累计解压体积硬上限（2 GiB），提前阻断 Zip Bomb。
const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// 解压目录树审计允许的最大嵌套深度，防止极端深目录触发递归栈溢出。
const MAX_EXTRACTED_TREE_DEPTH: usize = 64;

/// 常见发布资产归档格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// `.tar.gz` 或 `.tgz` 压缩归档。
    TarGz,
    /// `.zip` 压缩归档。
    Zip,
    /// 未打包的裸可执行文件资产（如 `bque.exe`、`bque-linux-x86_64`）。
    RawBinary,
}

impl ArchiveFormat {
    /// 根据资产文件名后缀推断归档格式。
    #[must_use]
    pub fn from_asset_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            Self::TarGz
        } else if lower.ends_with(".zip") {
            Self::Zip
        } else {
            Self::RawBinary
        }
    }
}

/// 检查字符串是否包含 NUL 或 ASCII 控制字符。
#[inline]
fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// 检查路径段是否呈现 Windows 盘符前缀（如 `C:` 或 `C:\evil`）。
#[inline]
fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':'
}

/// 检查单个路径段是否命中 Windows 保留设备名（如 `CON`、`NUL.txt`、`COM1`、`LPT9`）
/// 或包含会被 Win32 静默剥离的尾部点号/空格。
#[inline]
fn is_unsafe_windows_segment(segment: &str) -> bool {
    if segment.ends_with('.') || segment.ends_with(' ') {
        return true;
    }
    let stem = segment.split('.').next().unwrap_or(segment);
    let len = stem.len();
    if !(3..=4).contains(&len) || !stem.is_ascii() {
        return false;
    }
    if len == 3 {
        stem.eq_ignore_ascii_case("CON")
            || stem.eq_ignore_ascii_case("PRN")
            || stem.eq_ignore_ascii_case("AUX")
            || stem.eq_ignore_ascii_case("NUL")
    } else {
        let bytes = stem.as_bytes();
        let last = bytes[3];
        matches!(last, b'1'..=b'9')
            && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
    }
}

/// 校验归档或清单中的相对路径是否安全（禁止空路径、控制字符、绝对路径、盘符前缀、
/// Windows 保留设备名及 `..` 目录穿越）。
#[must_use]
pub fn is_safe_relative_path(raw: &str) -> bool {
    if has_control_chars(raw) || raw.ends_with(' ') {
        return false;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || has_windows_drive_prefix(trimmed)
    {
        return false;
    }
    sanitize_relative_path(Path::new(trimmed)).is_some()
}

/// 将相对路径规范化为仅包含普通路径段的安全 [`PathBuf`]；遇到越界成分返回 `None`。
#[must_use]
pub fn sanitize_relative_path(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                // 兼容在非 Windows 平台上检测 Windows 盘符风格前缀（如 `C:\evil`）、保留设备名与控制字符
                let part_str = part.to_string_lossy();
                if has_control_chars(&part_str) || has_windows_drive_prefix(&part_str) {
                    return None;
                }
                if part_str.contains('\\') {
                    for sub in part_str.split('\\') {
                        if sub.is_empty() || sub == "." {
                            continue;
                        }
                        if sub == ".."
                            || has_windows_drive_prefix(sub)
                            || is_unsafe_windows_segment(sub)
                        {
                            return None;
                        }
                        out.push(sub);
                    }
                } else {
                    if is_unsafe_windows_segment(&part_str) {
                        return None;
                    }
                    out.push(part);
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 校验归档内部条目路径（兼容 `tar` / `zip` 输出的目录尾斜杠与根占位 `.` / `./`）。
fn validate_archive_entry_path(raw: &str) -> UpdateResult<()> {
    let cleaned = raw.trim_end_matches('\r');
    if cleaned.is_empty() || has_control_chars(cleaned) {
        return Err(UpdateError::UnsafePath(raw.to_string()));
    }
    if cleaned.starts_with('/') || cleaned.starts_with('\\') || has_windows_drive_prefix(cleaned) {
        return Err(UpdateError::UnsafePath(cleaned.to_string()));
    }
    // 放行归档工具常见的根目录占位项（`.` 或 `./`）
    let without_trailing_sep = cleaned.trim_end_matches(['/', '\\']);
    if without_trailing_sep == "." {
        return Ok(());
    }
    if !is_safe_relative_path(without_trailing_sep) {
        return Err(UpdateError::UnsafePath(cleaned.to_string()));
    }
    Ok(())
}

/// 递归审计解压落盘目录树（使用 `symlink_metadata` 绝不跟随软链），
/// 阻断任何符号链接、硬链之外的特殊设备文件、越界路径组件及超深/超多条目目录树。
pub fn validate_extracted_tree(dest_dir: &Path) -> UpdateResult<()> {
    let mut entry_count = 0usize;
    validate_extracted_tree_recursive(dest_dir, dest_dir, 0, &mut entry_count)
}

fn validate_extracted_tree_recursive(
    root: &Path,
    current: &Path,
    depth: usize,
    entry_count: &mut usize,
) -> UpdateResult<()> {
    if depth > MAX_EXTRACTED_TREE_DEPTH {
        return Err(UpdateError::UnsafePath(format!(
            "extracted archive directory depth exceeds maximum allowed {MAX_EXTRACTED_TREE_DEPTH}"
        )));
    }
    let entries = fs::read_dir(current)?;
    for entry in entries {
        let entry = entry?;
        *entry_count = entry_count.saturating_add(1);
        if *entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(UpdateError::Extract(format!(
                "extracted archive exceeds maximum allowed entry count ({MAX_ARCHIVE_ENTRIES})"
            )));
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();

        let rel = path
            .strip_prefix(root)
            .map_err(|_| UpdateError::UnsafePath(path.display().to_string()))?;
        let rel_str = rel.to_string_lossy();
        if !is_safe_relative_path(&rel_str) {
            return Err(UpdateError::UnsafePath(rel_str.into_owned()));
        }

        if file_type.is_symlink() || (!file_type.is_file() && !file_type.is_dir()) {
            return Err(UpdateError::UnsafePath(format!(
                "forbidden symlink or special file in extracted archive: {rel_str}"
            )));
        }

        if file_type.is_dir() {
            validate_extracted_tree_recursive(root, &path, depth + 1, entry_count)?;
        }
    }
    Ok(())
}

/// 防止相对路径以 `-` 开头时被外部 CLI 工具误解析为命令行选项。
fn safe_cli_path(path: &Path) -> PathBuf {
    if path.is_relative() && path.to_str().is_some_and(|raw| raw.starts_with('-')) {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// 校验归档文件自身必须为非符号链接的普通文件，阻断符号链接重定向读取。
fn ensure_regular_non_symlink_archive(archive_path: &Path) -> UpdateResult<()> {
    let meta = fs::symlink_metadata(archive_path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(UpdateError::UnsafePath(format!(
            "archive path must be a regular non-symlink file: {}",
            archive_path.display()
        )));
    }
    Ok(())
}

/// 解压前通过 `tar -tzf` 与 `tar -tvzf` 预检 `.tar.gz` / `.tgz` 归档中的路径与条目类型。
fn preflight_validate_tar_gz(archive_path: &Path) -> UpdateResult<()> {
    let safe_archive = safe_cli_path(archive_path);
    let list_out = Command::new("tar")
        .args(["-tzf"])
        .arg(&safe_archive)
        .output()
        .map_err(|err| UpdateError::Extract(format!("failed to invoke `tar -tzf`: {err}")))?;
    if !list_out.status.success() {
        return Err(UpdateError::Extract(format!(
            "`tar -tzf` preflight failed with status {}",
            list_out.status
        )));
    }
    let list_text = String::from_utf8_lossy(&list_out.stdout);
    let mut entry_count = 0usize;
    for line in list_text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        entry_count = entry_count.saturating_add(1);
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(UpdateError::Extract(format!(
                "tar archive exceeds maximum allowed entry count ({MAX_ARCHIVE_ENTRIES})"
            )));
        }
        validate_archive_entry_path(trimmed)?;
    }

    // 预检条目类型：阻断符号链接（l）、硬链接（h）及设备/管道节点（b/c/p）
    let verbose_out = Command::new("tar")
        .args(["-tvzf"])
        .arg(&safe_archive)
        .output()
        .map_err(|err| UpdateError::Extract(format!("failed to invoke `tar -tvzf`: {err}")))?;
    if !verbose_out.status.success() {
        return Err(UpdateError::Extract(format!(
            "`tar -tvzf` preflight failed with status {}",
            verbose_out.status
        )));
    }
    let verbose_text = String::from_utf8_lossy(&verbose_out.stdout);
    for line in verbose_text.lines() {
        let trimmed = line.trim_end_matches('\r');
        let Some(first_byte) = trimmed.as_bytes().first().copied() else {
            continue;
        };
        if matches!(first_byte, b'l' | b'h' | b'b' | b'c' | b'p') {
            return Err(UpdateError::UnsafePath(format!(
                "forbidden link or special entry in tar archive: {trimmed}"
            )));
        }
    }
    Ok(())
}

/// 解压前以纯 Rust 零依赖解析 ZIP Central Directory，预检所有条目路径与 Unix 软链/特殊文件权限位。
fn preflight_validate_zip(archive_path: &Path) -> UpdateResult<()> {
    let mut file = File::open(archive_path)?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        return Err(UpdateError::Extract(
            "invalid zip archive: file shorter than EOCD record".to_string(),
        ));
    }

    let search_len = file_len.min(ZIP_EOCD_MAX_SEARCH_BYTES) as usize;
    let search_start = file_len - search_len as u64;
    file.seek(SeekFrom::Start(search_start))?;
    let mut tail = vec![0u8; search_len];
    file.read_exact(&mut tail)?;

    // 从文件尾部逆向查找合法的 EOCD 签名
    let mut eocd_pos = None;
    let mut i = tail.len().saturating_sub(22);
    loop {
        if tail[i..i + 4] == ZIP_EOCD_SIG {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail.len() {
                eocd_pos = Some(i);
                break;
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }

    let Some(eocd_idx) = eocd_pos else {
        return Err(UpdateError::Extract(
            "invalid zip archive: missing end of central directory".to_string(),
        ));
    };

    let eocd = &tail[eocd_idx..];
    let total_entries = u16::from_le_bytes([eocd[10], eocd[11]]);
    let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]);
    let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]);

    // 仅当 EOCD 紧邻前方存在合法 ZIP64 EOCD Locator 签名时放行 ZIP64 哨兵值，
    // 防止攻击者在普通小 ZIP 中伪造 u16::MAX / u32::MAX 哨兵以绕过预检。
    if total_entries == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        let has_zip64_locator =
            eocd_idx >= 20 && tail[eocd_idx - 20..eocd_idx - 16] == ZIP64_EOCD_LOCATOR_SIG;
        if has_zip64_locator {
            return Ok(());
        }
        return Err(UpdateError::Extract(
            "invalid zip archive: ZIP64 sentinel without valid ZIP64 EOCD locator".to_string(),
        ));
    }

    if usize::from(total_entries) > MAX_ARCHIVE_ENTRIES {
        return Err(UpdateError::Extract(format!(
            "zip archive exceeds maximum allowed entry count ({total_entries} > {MAX_ARCHIVE_ENTRIES})"
        )));
    }

    let cd_size_u64 = u64::from(cd_size);
    let cd_offset_u64 = u64::from(cd_offset);
    if cd_size_u64 > ZIP_MAX_CD_BYTES
        || cd_offset_u64
            .checked_add(cd_size_u64)
            .is_none_or(|end| end > file_len)
    {
        return Err(UpdateError::Extract(
            "invalid zip archive: central directory bounds out of range".to_string(),
        ));
    }

    file.seek(SeekFrom::Start(cd_offset_u64))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;

    let mut pos = 0usize;
    let mut total_uncompressed: u64 = 0;
    for _ in 0..total_entries {
        if pos + 46 > cd.len() || cd[pos..pos + 4] != ZIP_CD_SIG {
            return Err(UpdateError::Extract(
                "invalid zip archive: truncated or corrupted central directory entry".to_string(),
            ));
        }
        let version_made_by = u16::from_le_bytes([cd[pos + 4], cd[pos + 5]]);
        let uncompressed_size =
            u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]);
        total_uncompressed = total_uncompressed.saturating_add(u64::from(uncompressed_size));
        if total_uncompressed > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
            return Err(UpdateError::Extract(format!(
                "zip archive total uncompressed size exceeds maximum allowed {MAX_ARCHIVE_UNCOMPRESSED_BYTES} bytes"
            )));
        }
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let external_attr =
            u32::from_le_bytes([cd[pos + 38], cd[pos + 39], cd[pos + 40], cd[pos + 41]]);

        let name_start = pos + 46;
        let Some(name_end) = name_start.checked_add(name_len) else {
            return Err(UpdateError::Extract(
                "invalid zip archive: entry name length overflow".to_string(),
            ));
        };
        if name_end > cd.len() {
            return Err(UpdateError::Extract(
                "invalid zip archive: entry name out of central directory bounds".to_string(),
            ));
        }

        let name_str = String::from_utf8_lossy(&cd[name_start..name_end]);
        validate_archive_entry_path(&name_str)?;

        // 检查 Unix 外部属性高 16 位文件类型（0o120000 软链及 FIFO/字符/块设备/套接字）
        if (version_made_by >> 8) == 3 {
            let unix_file_type = (external_attr >> 16) & 0o170_000;
            if matches!(
                unix_file_type,
                0o120_000 | 0o010_000 | 0o020_000 | 0o060_000 | 0o140_000
            ) {
                return Err(UpdateError::UnsafePath(format!(
                    "forbidden symlink or special entry in zip archive: {name_str}"
                )));
            }
        }

        pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| {
                UpdateError::Extract(
                    "invalid zip archive: central directory offset overflow".to_string(),
                )
            })?;
    }

    Ok(())
}

/// 归档解压抽象接缝。
pub trait ArchiveExtractor {
    /// 将 `archive_path` 解压至目标目录 `dest_dir`。
    fn extract(&self, archive_path: &Path, dest_dir: &Path) -> UpdateResult<()>;
}

/// 基于系统自带命令行工具的零依赖跨平台归档解压器。
///
/// - `.tar.gz` / `.tgz`：预检路径与文件类型后调用系统 `tar -xzf`（Unix 与现代 Windows 均内置）。
/// - `.zip`：预检 Central Directory 后，Windows 调用 PowerShell `Expand-Archive`，
///   Unix 优先调用 `unzip -oq`（若不可用则回退 `tar -xf`）。
/// - 解压完成后强制审计目标目录树，阻断任何软链或特殊节点并在失败时清理残余文件。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemArchiveExtractor;

/// 可解压的受支持归档格式（已排除 `RawBinary`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtractableFormat {
    TarGz,
    Zip,
}

impl ArchiveExtractor for SystemArchiveExtractor {
    fn extract(&self, archive_path: &Path, dest_dir: &Path) -> UpdateResult<()> {
        ensure_regular_non_symlink_archive(archive_path)?;

        let file_name = archive_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let format = match ArchiveFormat::from_asset_name(file_name) {
            ArchiveFormat::TarGz => ExtractableFormat::TarGz,
            ArchiveFormat::Zip => ExtractableFormat::Zip,
            ArchiveFormat::RawBinary => {
                return Err(UpdateError::Extract(format!(
                    "cannot extract raw binary asset `{file_name}` as archive"
                )));
            }
        };

        // 1. 解压前预检：在触发系统解压进程前拦截目录穿越、软链、Zip Bomb 与特殊节点
        match format {
            ExtractableFormat::TarGz => preflight_validate_tar_gz(archive_path)?,
            ExtractableFormat::Zip => preflight_validate_zip(archive_path)?,
        }

        fs::create_dir_all(dest_dir)?;
        let safe_archive = safe_cli_path(archive_path);
        let safe_dest = safe_cli_path(dest_dir);

        let status = match format {
            ExtractableFormat::TarGz => Command::new("tar")
                .args(["-xzf"])
                .arg(&safe_archive)
                .arg("-C")
                .arg(&safe_dest)
                .status()
                .map_err(|err| UpdateError::Extract(format!("failed to invoke `tar`: {err}")))?,
            ExtractableFormat::Zip => {
                if cfg!(windows) {
                    // 通过环境变量传递路径，彻底避免 PowerShell 单引号或 Unicode 智能引号转义注入
                    Command::new("powershell")
                        .args([
                            "-NoProfile",
                            "-NonInteractive",
                            "-Command",
                            "Expand-Archive -LiteralPath $env:UNBOUND_ARCHIVE_PATH -DestinationPath $env:UNBOUND_DEST_DIR -Force",
                        ])
                        .env("UNBOUND_ARCHIVE_PATH", archive_path)
                        .env("UNBOUND_DEST_DIR", dest_dir)
                        .status()
                        .map_err(|err| {
                            UpdateError::Extract(format!("failed to invoke `powershell`: {err}"))
                        })?
                } else {
                    match Command::new("unzip")
                        .args(["-oq"])
                        .arg(&safe_archive)
                        .arg("-d")
                        .arg(&safe_dest)
                        .status()
                    {
                        Ok(status) => status,
                        Err(_) => Command::new("tar")
                            .args(["-xf"])
                            .arg(&safe_archive)
                            .arg("-C")
                            .arg(&safe_dest)
                            .status()
                            .map_err(|err| {
                                UpdateError::Extract(format!(
                                    "failed to invoke `unzip` or `tar`: {err}"
                                ))
                            })?,
                    }
                }
            }
        };

        if !status.success() {
            return Err(UpdateError::Extract(format!(
                "system archive extractor exited with status {status}"
            )));
        }

        // 2. 解压后纵深审计：确保落盘目录树不包含任何软链或非普通文件节点，失败则尽力清理
        if let Err(err) = validate_extracted_tree(dest_dir) {
            let _ = fs::remove_dir_all(dest_dir);
            return Err(err);
        }

        Ok(())
    }
}

/// 供离线单元测试使用的内存归档解压桩。
///
/// 按预置的相对路径与字节内容直接写入 `dest_dir`，并强制执行路径穿越检查。
#[derive(Debug, Default, Clone)]
pub struct MemoryArchiveExtractor {
    entries: Vec<(String, Vec<u8>)>,
    forced_error: Option<String>,
}

impl MemoryArchiveExtractor {
    /// 创建空的内存解压桩。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 添加一个待解出的相对路径文件条目。
    #[must_use]
    pub fn with_file(
        mut self,
        relative_path: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> Self {
        self.entries.push((relative_path.into(), bytes.into()));
        self
    }

    /// 注入确定的解压失败错误（用于测试异常路径）。
    #[must_use]
    pub fn with_error(mut self, message: impl Into<String>) -> Self {
        self.forced_error = Some(message.into());
        self
    }
}

impl ArchiveExtractor for MemoryArchiveExtractor {
    fn extract(&self, _archive_path: &Path, dest_dir: &Path) -> UpdateResult<()> {
        if let Some(err) = &self.forced_error {
            return Err(UpdateError::Extract(err.clone()));
        }
        fs::create_dir_all(dest_dir)?;
        for (raw_path, bytes) in &self.entries {
            if !is_safe_relative_path(raw_path) {
                return Err(UpdateError::UnsafePath(raw_path.clone()));
            }
            let Some(safe_rel) = sanitize_relative_path(Path::new(raw_path)) else {
                return Err(UpdateError::UnsafePath(raw_path.clone()));
            };
            let out = dest_dir.join(safe_rel);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(out, bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "unbound_updater_archive_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 构造最小无压缩（Store）ZIP 字节流，便于离线构造路径穿越与软链攻击样本。
    fn build_minimal_zip(entries: &[(&str, &[u8], u16, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for (name, data, version_made_by, external_attr) in entries {
            let local_offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;

            // Local File Header
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // store
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (预检不依赖解压数据)
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central Directory File Header
            cd.extend_from_slice(&ZIP_CD_SIG);
            cd.extend_from_slice(&version_made_by.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            cd.extend_from_slice(&external_attr.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        // End of Central Directory
        out.extend_from_slice(&ZIP_EOCD_SIG);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn path_validation_rejects_control_chars_and_embedded_drive_prefixes() {
        assert!(!is_safe_relative_path("app\0.bin"));
        assert!(!is_safe_relative_path("dir/file\nname"));
        assert!(!is_safe_relative_path("sub\\C:\\evil.exe"));
        assert!(!is_safe_relative_path("sub\\..\\outside"));
        assert!(!is_safe_relative_path("/etc/passwd"));
        assert!(is_safe_relative_path("bin/app-v2.exe"));
        assert!(is_safe_relative_path("./bin/app-v2"));
    }

    #[test]
    fn zip_preflight_rejects_traversal_and_unix_symlink_entries() {
        let root = unique_temp_dir("zip_preflight");

        // 1. 目录穿越 ZIP
        let traversal_zip = root.join("traversal.zip");
        fs::write(
            &traversal_zip,
            build_minimal_zip(&[("../outside.txt", b"pwned", 3 << 8, 0o100_644 << 16)]),
        )
        .unwrap();
        let err = SystemArchiveExtractor
            .extract(&traversal_zip, &root.join("out_traversal"))
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath, got {err:?}"
        );
        assert!(!root.join("outside.txt").exists());

        // 2. Unix 符号链接 ZIP（mode 0o120777）
        let symlink_zip = root.join("symlink.zip");
        fs::write(
            &symlink_zip,
            build_minimal_zip(&[("evil_link", b"/etc/passwd", 3 << 8, 0o120_777 << 16)]),
        )
        .unwrap();
        let err = SystemArchiveExtractor
            .extract(&symlink_zip, &root.join("out_symlink"))
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath for zip symlink, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn tar_gz_preflight_blocks_symlink_archive_before_extraction() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir("tar_symlink");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("app.bin"), b"ok").unwrap();
        symlink("/etc/passwd", src.join("escape_link")).unwrap();

        let archive = root.join("malicious.tar.gz");
        let status = Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());

        let dest = root.join("extracted");
        let err = SystemArchiveExtractor.extract(&archive, &dest).unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath for tar symlink, got {err:?}"
        );
        assert!(
            !dest.exists(),
            "preflight must abort before creating dest_dir"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn validate_extracted_tree_rejects_symlinks_without_following() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir("tree_audit");
        let outside = root.join("outside");
        let extracted = root.join("extracted");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&extracted).unwrap();
        fs::write(outside.join("secret.txt"), b"top-secret").unwrap();
        symlink(&outside, extracted.join("escape_dir")).unwrap();

        let err = validate_extracted_tree(&extracted).unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath from tree audit, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn path_validation_rejects_windows_reserved_device_names_and_trailing_dots_or_spaces() {
        for bad in [
            "CON",
            "con.txt",
            "PRN",
            "aux.dll",
            "NUL",
            "nul.exe",
            "COM1",
            "com9.bin",
            "LPT1",
            "lpt9.dat",
            "sub/NUL.txt",
            "dir\\COM3",
            "bin/file.",
            "bin/file ",
            "sub./app.bin",
        ] {
            assert!(
                !is_safe_relative_path(bad),
                "expected `{bad}` to be rejected as unsafe path"
            );
        }

        for good in [
            "console.exe",
            "COM10.bin",
            "null.txt",
            ".hidden",
            "bin/app.v2.exe",
            "assets/icon-1.png",
        ] {
            assert!(
                is_safe_relative_path(good),
                "expected `{good}` to be accepted as safe path"
            );
        }
    }

    #[test]
    fn zip_preflight_rejects_forged_zip64_sentinel_and_uncompressed_bomb() {
        let root = unique_temp_dir("zip_sentinel_bomb");

        // 1. 伪造 ZIP64 哨兵（无 ZIP64 EOCD Locator）必须被拒绝，防止绕过预检
        let mut forged = build_minimal_zip(&[("ok.txt", b"hello", 3 << 8, 0o100_644 << 16)]);
        let eocd_start = forged.len() - 22;
        forged[eocd_start + 12..eocd_start + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        let forged_zip = root.join("forged_zip64.zip");
        fs::write(&forged_zip, forged).unwrap();
        let err = SystemArchiveExtractor
            .extract(&forged_zip, &root.join("out_forged"))
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::Extract(ref msg) if msg.contains("ZIP64 sentinel")),
            "expected Extract error for forged ZIP64 sentinel, got {err:?}"
        );

        // 2. 伪造超大未压缩体积（单条目声明 3 GiB，超过 2 GiB 上限）必须在解压前拦截
        let mut bomb = build_minimal_zip(&[("bomb.bin", b"tiny", 3 << 8, 0o100_644 << 16)]);
        // 定位 Central Directory 条目偏移（Local File Header = 30 + 8 + 4 = 42）
        let cd_pos = 30 + "bomb.bin".len() + "tiny".len();
        assert_eq!(&bomb[cd_pos..cd_pos + 4], &ZIP_CD_SIG);
        let three_gib: u32 = 3 * 1024 * 1024 * 1024;
        bomb[cd_pos + 24..cd_pos + 28].copy_from_slice(&three_gib.to_le_bytes());
        let bomb_zip = root.join("bomb.zip");
        fs::write(&bomb_zip, bomb).unwrap();
        let err = SystemArchiveExtractor
            .extract(&bomb_zip, &root.join("out_bomb"))
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::Extract(ref msg) if msg.contains("uncompressed size")),
            "expected Extract error for zip bomb, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn extract_rejects_symlink_archive_path_and_deep_tree_depth() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir("symlink_and_depth");
        let real_zip = root.join("real.zip");
        fs::write(
            &real_zip,
            build_minimal_zip(&[("ok.txt", b"ok", 3 << 8, 0o100_644 << 16)]),
        )
        .unwrap();
        let link_zip = root.join("link.zip");
        symlink(&real_zip, &link_zip).unwrap();

        let err = SystemArchiveExtractor
            .extract(&link_zip, &root.join("out_link"))
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(_)),
            "expected UnsafePath for symlink archive path, got {err:?}"
        );

        // 构造超过 MAX_EXTRACTED_TREE_DEPTH 的嵌套目录树
        let deep_root = root.join("deep");
        let mut cur = deep_root.clone();
        for i in 0..=(MAX_EXTRACTED_TREE_DEPTH + 2) {
            cur = cur.join(format!("d{i}"));
        }
        fs::create_dir_all(&cur).unwrap();
        let err = validate_extracted_tree(&deep_root).unwrap_err();
        assert!(
            matches!(err, UpdateError::UnsafePath(ref msg) if msg.contains("depth exceeds")),
            "expected UnsafePath for excessive tree depth, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
