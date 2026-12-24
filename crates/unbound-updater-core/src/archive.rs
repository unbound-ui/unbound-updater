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
/// ZIP Central Directory File Header 签名（小端 `0x02014b50`）。
const ZIP_CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
/// ZIP EOCD 最小固定长度（22 字节）与最大注释长度（65535 字节）之和。
const ZIP_EOCD_MAX_SEARCH_BYTES: u64 = 22 + 65_535;
/// ZIP Central Directory 预检上限（32 MiB），防止恶意畸形头触发内存耗尽。
const ZIP_MAX_CD_BYTES: u64 = 32 * 1024 * 1024;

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

/// 校验归档或清单中的相对路径是否安全（禁止空路径、控制字符、绝对路径、盘符前缀及 `..` 目录穿越）。
#[must_use]
pub fn is_safe_relative_path(raw: &str) -> bool {
    if has_control_chars(raw) {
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
                // 兼容在非 Windows 平台上检测 Windows 盘符风格前缀（如 `C:\evil`）与控制字符
                let part_str = part.to_string_lossy();
                if has_control_chars(&part_str) || has_windows_drive_prefix(&part_str) {
                    return None;
                }
                if part_str.contains('\\') {
                    for sub in part_str.split('\\') {
                        if sub.is_empty() || sub == "." {
                            continue;
                        }
                        if sub == ".." || has_windows_drive_prefix(sub) {
                            return None;
                        }
                        out.push(sub);
                    }
                } else {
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
/// 阻断任何符号链接、硬链之外的特殊设备文件或越界路径组件。
pub fn validate_extracted_tree(dest_dir: &Path) -> UpdateResult<()> {
    validate_extracted_tree_recursive(dest_dir, dest_dir)
}

fn validate_extracted_tree_recursive(root: &Path, current: &Path) -> UpdateResult<()> {
    let entries = fs::read_dir(current)?;
    for entry in entries {
        let entry = entry?;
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
            validate_extracted_tree_recursive(root, &path)?;
        }
    }
    Ok(())
}

/// 解压前通过 `tar -tzf` 与 `tar -tvzf` 预检 `.tar.gz` / `.tgz` 归档中的路径与条目类型。
fn preflight_validate_tar_gz(archive_path: &Path) -> UpdateResult<()> {
    let list_out = Command::new("tar")
        .args(["-tzf"])
        .arg(archive_path)
        .output()
        .map_err(|err| UpdateError::Extract(format!("failed to invoke `tar -tzf`: {err}")))?;
    if !list_out.status.success() {
        return Err(UpdateError::Extract(format!(
            "`tar -tzf` preflight failed with status {}",
            list_out.status
        )));
    }
    let list_text = String::from_utf8_lossy(&list_out.stdout);
    for line in list_text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        validate_archive_entry_path(trimmed)?;
    }

    // 预检条目类型：阻断符号链接（l）、硬链接（h）及设备/管道节点（b/c/p）
    let verbose_out = Command::new("tar")
        .args(["-tvzf"])
        .arg(archive_path)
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

    // ZIP64 哨兵值交由解压后目录树审计兜底，避免误伤合法超大归档
    if total_entries == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        return Ok(());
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
    for _ in 0..total_entries {
        if pos + 46 > cd.len() || cd[pos..pos + 4] != ZIP_CD_SIG {
            return Err(UpdateError::Extract(
                "invalid zip archive: truncated or corrupted central directory entry".to_string(),
            ));
        }
        let version_made_by = u16::from_le_bytes([cd[pos + 4], cd[pos + 5]]);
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

impl ArchiveExtractor for SystemArchiveExtractor {
    fn extract(&self, archive_path: &Path, dest_dir: &Path) -> UpdateResult<()> {
        let file_name = archive_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let format = ArchiveFormat::from_asset_name(file_name);

        // 1. 解压前预检：在触发系统解压进程前拦截目录穿越、软链与特殊节点
        match format {
            ArchiveFormat::TarGz => preflight_validate_tar_gz(archive_path)?,
            ArchiveFormat::Zip => preflight_validate_zip(archive_path)?,
            ArchiveFormat::RawBinary => {
                return Err(UpdateError::Extract(format!(
                    "cannot extract raw binary asset `{file_name}` as archive"
                )));
            }
        }

        fs::create_dir_all(dest_dir)?;

        let status = match format {
            ArchiveFormat::TarGz => Command::new("tar")
                .args(["-xzf"])
                .arg(archive_path)
                .arg("-C")
                .arg(dest_dir)
                .status()
                .map_err(|err| UpdateError::Extract(format!("failed to invoke `tar`: {err}")))?,
            ArchiveFormat::Zip => {
                if cfg!(windows) {
                    let archive = archive_path.display().to_string().replace('\'', "''");
                    let dest = dest_dir.display().to_string().replace('\'', "''");
                    let script = format!(
                        "Expand-Archive -LiteralPath '{archive}' -DestinationPath '{dest}' -Force"
                    );
                    Command::new("powershell")
                        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                        .status()
                        .map_err(|err| {
                            UpdateError::Extract(format!("failed to invoke `powershell`: {err}"))
                        })?
                } else {
                    match Command::new("unzip")
                        .args(["-oq"])
                        .arg(archive_path)
                        .arg("-d")
                        .arg(dest_dir)
                        .status()
                    {
                        Ok(status) => status,
                        Err(_) => Command::new("tar")
                            .args(["-xf"])
                            .arg(archive_path)
                            .arg("-C")
                            .arg(dest_dir)
                            .status()
                            .map_err(|err| {
                                UpdateError::Extract(format!(
                                    "failed to invoke `unzip` or `tar`: {err}"
                                ))
                            })?,
                    }
                }
            }
            ArchiveFormat::RawBinary => unreachable!("raw binary rejected before extraction"),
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
}
