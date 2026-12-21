//! 远端发布源抽象（[`ReleaseSource`]）、零重依赖 GitHub Releases 实现与离线测试桩。
//!
//! 默认 [`GitHubReleaseSource`] 基于系统自带 `curl`（Windows 为 `curl.exe`）完成发布发现与下载，
//! 不引入任何异步运行时或重型 TLS 依赖；当需要校验平台资产真实存在时，
//! 无论 Stable 还是 Preview 通道均统一查询 `/repos/{repo}/releases?per_page=20`
//! 并通过零依赖深度感知 JSON 扫描器解析顶层字段与 `assets` 列表。

use std::collections::BTreeMap;
use std::process::Command;

use crate::error::{UpdateError, UpdateResult};
use crate::version::{ReleaseChannel, SemVer, VersionPolicy, normalize_tag};

/// GitHub Release 下的单个发布资产条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    /// 资产文件名（如 `update-manifest-linux-x64.json`、`app-windows-x64.zip`）。
    pub name: String,
    /// 资产公开下载直链（`browser_download_url`）。
    pub browser_download_url: String,
    /// 资产字节大小。
    pub size: u64,
}

impl ReleaseAsset {
    /// 构造发布资产元数据。
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        browser_download_url: impl Into<String>,
        size: u64,
    ) -> Self {
        Self {
            name: name.into(),
            browser_download_url: browser_download_url.into(),
            size,
        }
    }
}

/// 远端单个发布版本的元数据摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseMetadata {
    /// 规范化后的 Git Tag（带前导 `v`，如 `v0.3.0`）。
    pub tag: String,
    /// 解析后的语义化版本号。
    pub version: SemVer,
    /// 是否标记为草稿发布（通道过滤时始终跳过草稿）。
    pub draft: bool,
    /// 是否标记为预发布版本。
    pub prerelease: bool,
    /// 发布详情页 URL（用于终端提示或日志展示）。
    pub release_url: String,
    /// 该发布版本下资产下载基址（不含末尾斜杠，如 `https://github.com/org/repo/releases/download/v0.3.0`）。
    pub download_base_url: String,
    /// 该发布版本下已实际上传的资产列表。
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseMetadata {
    /// 按 GitHub Releases 标准 URL 规则构造发布元数据。
    pub fn github(repo: &str, raw_tag: &str, prerelease: bool) -> UpdateResult<Self> {
        let (tag, version) = normalize_tag(raw_tag)?;
        let is_pre = prerelease || version.is_prerelease();
        Ok(Self {
            release_url: format!("https://github.com/{repo}/releases/tag/{tag}"),
            download_base_url: format!("https://github.com/{repo}/releases/download/{tag}"),
            tag,
            version,
            draft: false,
            prerelease: is_pre,
            assets: Vec::new(),
        })
    }

    /// 标记该发布是否为草稿。
    #[must_use]
    pub const fn with_draft(mut self, draft: bool) -> Self {
        self.draft = draft;
        self
    }

    /// 批量替换该发布的资产列表。
    #[must_use]
    pub fn with_assets(mut self, assets: Vec<ReleaseAsset>) -> Self {
        self.assets = assets;
        self
    }

    /// 追加单个发布资产。
    #[must_use]
    pub fn with_asset(mut self, asset: ReleaseAsset) -> Self {
        self.assets.push(asset);
        self
    }

    /// 判断 `assets` 中是否真实包含指定名称的资产。
    #[must_use]
    pub fn has_asset(&self, asset_name: &str) -> bool {
        self.assets.iter().any(|asset| asset.name == asset_name)
    }

    /// 判断 `assets` 中是否真实包含全部必需资产（空切片恒返回 `true`）。
    #[must_use]
    pub fn has_all_assets(&self, required_assets: &[&str]) -> bool {
        required_assets
            .iter()
            .all(|required| self.has_asset(required))
    }

    /// 按文件名查找已上传资产的元数据。
    #[must_use]
    pub fn find_asset(&self, asset_name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == asset_name)
    }

    /// 拼装指定资产文件的完整下载 URL。
    #[must_use]
    pub fn asset_url(&self, asset_name: &str) -> String {
        if let Some(asset) = self.find_asset(asset_name)
            && !asset.browser_download_url.is_empty()
        {
            return asset.browser_download_url.clone();
        }
        format!(
            "{}/{}",
            self.download_base_url.trim_end_matches('/'),
            asset_name
        )
    }
}

/// 发布元数据查询与资产下载抽象接缝。
///
/// 通过该 trait 将网络访问与更新编排逻辑彻底解耦，便于在无网环境中注入 [`MemoryReleaseSource`]
/// 进行 100% 确定性单测。
pub trait ReleaseSource {
    /// 拉取目标仓库的候选发布列表。
    fn list_releases(&self, repo: &str) -> UpdateResult<Vec<ReleaseMetadata>>;

    /// 按 [`VersionPolicy`] 查找最新匹配版本。
    fn fetch_latest_release(
        &self,
        repo: &str,
        policy: &VersionPolicy,
    ) -> UpdateResult<ReleaseMetadata> {
        let releases = self.list_releases(repo)?;
        policy.select_latest(&releases).cloned().ok_or_else(|| {
            UpdateError::ReleaseNotFound(format!(
                "no release matching channel {:?} in `{repo}`",
                policy.channel
            ))
        })
    }

    /// 按 [`VersionPolicy`] 与必需资产清单查找最新且资产就绪的发布版本。
    ///
    /// 无论 Stable 还是 Preview 通道，均通过 `list_releases` 校验 `draft == false`、
    /// 通道策略与全部 `required_assets` 均真实存在；若最新发布的当前平台资产尚未上传，
    /// 会自动跳过并继续检查更早版本；若无任何符合条件的版本，返回 `Ok(None)`（绝不报错）。
    fn fetch_latest_ready_release(
        &self,
        repo: &str,
        policy: &VersionPolicy,
        required_assets: &[&str],
    ) -> UpdateResult<Option<ReleaseMetadata>> {
        let releases = self.list_releases(repo)?;
        Ok(policy
            .select_latest_with_assets(&releases, required_assets)
            .cloned())
    }

    /// 按显式标签定位单个发布版本（默认优先从发布列表查找，未命中则按 GitHub 标准规则构造）。
    fn fetch_release_by_tag(&self, repo: &str, raw_tag: &str) -> UpdateResult<ReleaseMetadata> {
        let (normalized, ver) = normalize_tag(raw_tag)?;
        if let Ok(releases) = self.list_releases(repo)
            && let Some(found) = releases
                .into_iter()
                .find(|r| r.tag == normalized || r.version == ver)
        {
            return Ok(found);
        }
        ReleaseMetadata::github(repo, &normalized, ver.is_prerelease())
    }

    /// 从指定 URL 下载完整字节内容。
    fn download_bytes(&self, url: &str) -> UpdateResult<Vec<u8>>;
}

/// 从 GitHub `/releases/latest` 重定向后的最终 URL（如 `.../releases/tag/v0.2.0`）提取 Tag。
#[must_use]
pub fn extract_tag_from_redirect_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let (_, tag) = trimmed.rsplit_once("/tag/")?;
    let clean = tag.split(['?', '#']).next().unwrap_or(tag);
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

/// 基于系统 `curl` 的零重依赖 GitHub Releases 发布源实现。
#[derive(Debug, Clone)]
pub struct GitHubReleaseSource {
    /// 请求头 `User-Agent` 值。
    pub user_agent: String,
    /// 连接超时秒数。
    pub connect_timeout_secs: u64,
    /// 元数据查询总超时秒数。
    pub metadata_timeout_secs: u64,
    /// 二进制资产下载总超时秒数。
    pub download_timeout_secs: u64,
}

impl Default for GitHubReleaseSource {
    fn default() -> Self {
        Self {
            user_agent: String::from("unbound-updater"),
            connect_timeout_secs: 15,
            metadata_timeout_secs: 30,
            download_timeout_secs: 300,
        }
    }
}

impl GitHubReleaseSource {
    /// 自定义 `User-Agent` 请求头。
    #[must_use]
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// 通过 HTTP 重定向探测最新稳定版标签，供不校验资产列表的旧版调用路径使用。
    fn fetch_latest_stable_via_redirect(&self, repo: &str) -> Option<ReleaseMetadata> {
        let latest_url = format!("https://github.com/{repo}/releases/latest");
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let connect_timeout = self.connect_timeout_secs.to_string();
        let max_time = self.metadata_timeout_secs.to_string();

        let output = Command::new(curl_bin)
            .args([
                "-fsSLI",
                "--connect-timeout",
                &connect_timeout,
                "--max-time",
                &max_time,
                "-H",
                &format!("User-Agent: {}", self.user_agent),
                "-o",
                null_sink,
                "-w",
                "%{url_effective}",
                &latest_url,
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let final_url = String::from_utf8_lossy(&output.stdout);
        let tag = extract_tag_from_redirect_url(&final_url)?;
        ReleaseMetadata::github(repo, &tag, false).ok()
    }
}

impl ReleaseSource for GitHubReleaseSource {
    fn list_releases(&self, repo: &str) -> UpdateResult<Vec<ReleaseMetadata>> {
        let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=20");
        let bytes = self.download_bytes(&api_url)?;
        let text = String::from_utf8_lossy(&bytes);
        parse_github_releases_json(repo, &text)
    }

    fn fetch_latest_release(
        &self,
        repo: &str,
        policy: &VersionPolicy,
    ) -> UpdateResult<ReleaseMetadata> {
        if policy.channel == ReleaseChannel::Stable
            && let Some(meta) = self.fetch_latest_stable_via_redirect(repo)
            && policy.accepts_release(&meta)
        {
            return Ok(meta);
        }
        let releases = self.list_releases(repo)?;
        policy.select_latest(&releases).cloned().ok_or_else(|| {
            UpdateError::ReleaseNotFound(format!(
                "no release matching channel {:?} in `{repo}`",
                policy.channel
            ))
        })
    }

    fn download_bytes(&self, url: &str) -> UpdateResult<Vec<u8>> {
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let connect_timeout = self.connect_timeout_secs.to_string();
        let max_time = self.download_timeout_secs.to_string();
        let output = Command::new(curl_bin)
            .args([
                "-fsSL",
                "--connect-timeout",
                &connect_timeout,
                "--max-time",
                &max_time,
                "-H",
                &format!("User-Agent: {}", self.user_agent),
                url,
            ])
            .output()
            .map_err(|err| {
                UpdateError::Transport(format!("failed to invoke `{curl_bin}`: {err}"))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(UpdateError::Transport(format!(
                "`{curl_bin}` exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        Ok(output.stdout)
    }
}

/// 零依赖轻量解析 GitHub `/repos/{repo}/releases` JSON 数组中的非草稿发布条目与资产列表。
///
/// 仅提取每个顶层发布对象的直接字段 `tag_name`、`prerelease`、`draft` 与 `assets`
/// （含每条资产的 `name`、`browser_download_url`、`size`），不依赖 `serde_json`，
/// 且严格按 JSON 嵌套深度扫描，避免被 `body` Markdown 或嵌套 `author`/`uploader` 对象误匹配。
///
/// 若输入为空、HTML 劫持页、非 JSON 文本、API 错误对象（如限流 `{"message": "..."}`）
/// 或结构损坏/截断的数组，返回显式 [`UpdateError::InvalidManifest`] 错误，绝不静默返回空列表。
pub fn parse_github_releases_json(repo: &str, json: &str) -> UpdateResult<Vec<ReleaseMetadata>> {
    let objects = parse_top_level_json_object_array(json)?;
    let mut results = Vec::new();
    for obj in objects {
        let mut tag_raw: Option<String> = None;
        let mut draft = false;
        let mut prerelease = false;
        let mut assets = Vec::new();

        for (key, value_slice) in iter_top_level_object_fields(obj) {
            match key.as_str() {
                "draft" => {
                    if let Some(flag) = parse_json_bool_value(value_slice) {
                        draft = flag;
                    }
                }
                "prerelease" => {
                    if let Some(flag) = parse_json_bool_value(value_slice) {
                        prerelease = flag;
                    }
                }
                "tag_name" => {
                    tag_raw = parse_json_string_value(value_slice);
                }
                "assets" => {
                    assets = parse_github_release_assets_array(value_slice);
                }
                _ => {}
            }
        }

        if draft {
            continue;
        }
        let Some(tag_raw) = tag_raw else {
            continue;
        };
        if let Ok(meta) = ReleaseMetadata::github(repo, &tag_raw, prerelease) {
            results.push(meta.with_assets(assets));
        }
    }
    Ok(results)
}

/// 严格校验输入为顶层 JSON 对象数组（`[{...}, ...]` 或 `[]`），并返回每个顶层对象的原始切片。
fn parse_top_level_json_object_array(json: &str) -> UpdateResult<Vec<&str>> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::InvalidManifest(String::from(
            "GitHub releases response is empty",
        )));
    }
    if trimmed.starts_with('<') {
        return Err(UpdateError::InvalidManifest(String::from(
            "expected JSON array for GitHub releases, got HTML/markup",
        )));
    }
    if trimmed.starts_with('{') {
        if let Some((_, msg_slice)) = iter_top_level_object_fields(trimmed)
            .into_iter()
            .find(|(k, _)| k == "message")
            && let Some(message) = parse_json_string_value(msg_slice)
        {
            return Err(UpdateError::InvalidManifest(format!(
                "GitHub releases API returned error object: {message}"
            )));
        }
        return Err(UpdateError::InvalidManifest(String::from(
            "expected JSON array for GitHub releases, got JSON object",
        )));
    }

    let bytes = trimmed.as_bytes();
    if bytes.first() != Some(&b'[') {
        return Err(UpdateError::InvalidManifest(String::from(
            "expected JSON array for GitHub releases",
        )));
    }

    let mut pos = skip_json_ws(bytes, 1);
    let mut objects = Vec::new();
    if bytes.get(pos) == Some(&b']') {
        pos = skip_json_ws(bytes, pos + 1);
        if pos != bytes.len() {
            return Err(UpdateError::InvalidManifest(format!(
                "unexpected trailing content after GitHub releases JSON array at byte {pos}"
            )));
        }
        return Ok(objects);
    }

    loop {
        if bytes.get(pos) != Some(&b'{') {
            return Err(UpdateError::InvalidManifest(format!(
                "expected release JSON object inside array at byte {pos}"
            )));
        }
        let Some(obj_end) = scan_json_value_end(bytes, pos) else {
            return Err(UpdateError::InvalidManifest(String::from(
                "unterminated release JSON object in GitHub releases array",
            )));
        };
        objects.push(&trimmed[pos..obj_end]);
        pos = skip_json_ws(bytes, obj_end);
        match bytes.get(pos) {
            Some(b',') => {
                pos = skip_json_ws(bytes, pos + 1);
            }
            Some(b']') => {
                pos = skip_json_ws(bytes, pos + 1);
                if pos != bytes.len() {
                    return Err(UpdateError::InvalidManifest(format!(
                        "unexpected trailing content after GitHub releases JSON array at byte {pos}"
                    )));
                }
                return Ok(objects);
            }
            _ => {
                return Err(UpdateError::InvalidManifest(format!(
                    "expected ',' or ']' in GitHub releases JSON array at byte {pos}"
                )));
            }
        }
    }
}

/// 解析 GitHub Release 中的 `assets` JSON 数组，提取每条资产的 `name`、`browser_download_url` 与 `size`。
fn parse_github_release_assets_array(array_slice: &str) -> Vec<ReleaseAsset> {
    let trimmed = array_slice.trim();
    if !trimmed.starts_with('[') {
        return Vec::new();
    }
    let mut assets = Vec::new();
    for obj in split_top_level_json_objects(trimmed) {
        let mut name: Option<String> = None;
        let mut browser_download_url: Option<String> = None;
        let mut size: u64 = 0;

        for (key, value_slice) in iter_top_level_object_fields(obj) {
            match key.as_str() {
                "name" => name = parse_json_string_value(value_slice),
                "browser_download_url" => {
                    browser_download_url = parse_json_string_value(value_slice);
                }
                "size" => {
                    if let Some(parsed) = parse_json_u64_value(value_slice) {
                        size = parsed;
                    }
                }
                _ => {}
            }
        }

        if let Some(name) = name
            && !name.is_empty()
        {
            assets.push(ReleaseAsset {
                name,
                browser_download_url: browser_download_url.unwrap_or_default(),
                size,
            });
        }
    }
    assets
}

/// 将 JSON 数组（或单个 JSON 对象）拆分为顶层 `{ ... }` 切片集合。
fn split_top_level_json_objects(json: &str) -> Vec<&str> {
    let mut objects = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = None;

    for (idx, ch) in json.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && let Some(begin) = start.take()
                {
                    objects.push(&json[begin..=idx]);
                }
            }
            _ => {}
        }
    }
    objects
}

/// 遍历单个 JSON 对象 `{ ... }` 的全部直接顶层 `(key, raw_value_slice)` 键值对。
fn iter_top_level_object_fields(obj: &str) -> Vec<(String, &str)> {
    let bytes = obj.as_bytes();
    let mut pos = skip_json_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        return Vec::new();
    }
    pos += 1;

    let mut fields = Vec::new();
    loop {
        pos = skip_json_ws(bytes, pos);
        match bytes.get(pos) {
            Some(b'}') | None => break,
            Some(b',') => {
                pos += 1;
                continue;
            }
            Some(b'"') => {}
            Some(_) => break,
        }

        let Some((key, next_pos)) = scan_json_string(obj, pos) else {
            break;
        };
        pos = skip_json_ws(bytes, next_pos);
        if bytes.get(pos) != Some(&b':') {
            break;
        }
        pos = skip_json_ws(bytes, pos + 1);
        let value_start = pos;
        let Some(value_end) = scan_json_value_end(bytes, value_start) else {
            break;
        };
        fields.push((key, &obj[value_start..value_end]));
        pos = value_end;
    }
    fields
}

fn skip_json_ws(bytes: &[u8], mut pos: usize) -> usize {
    while let Some(&b) = bytes.get(pos) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// 从 `start`（必须指向 `"`）解析 JSON 字符串并返回 `(解码后字符串, 结束引号后的字节偏移)`。
fn scan_json_string(input: &str, start: usize) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = input[start + 1..].char_indices();
    while let Some((rel_idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, start + 1 + rel_idx + 1)),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            let (_, h) = chars.next()?;
                            hex.push(h);
                        }
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(decoded) = char::from_u32(code)
                        {
                            out.push(decoded);
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

/// 扫描自 `start` 起单个完整 JSON 值（对象、数组、字符串、数字或字面量）的结束字节偏移。
fn scan_json_value_end(bytes: &[u8], start: usize) -> Option<usize> {
    let &first = bytes.get(start)?;
    match first {
        b'"' => {
            let mut pos = start + 1;
            let mut escaped = false;
            while let Some(&b) = bytes.get(pos) {
                pos += 1;
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    return Some(pos);
                }
            }
            None
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_string = false;
            let mut escaped = false;
            let mut pos = start;
            while let Some(&b) = bytes.get(pos) {
                pos += 1;
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_string = false;
                    }
                    continue;
                }
                match b {
                    b'"' => in_string = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Some(pos);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => {
            let mut pos = start;
            while let Some(&b) = bytes.get(pos) {
                if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                pos += 1;
            }
            if pos > start { Some(pos) } else { None }
        }
    }
}

fn parse_json_string_value(slice: &str) -> Option<String> {
    let trimmed = slice.trim();
    scan_json_string(trimmed, 0).map(|(decoded, _)| decoded)
}

fn parse_json_bool_value(slice: &str) -> Option<bool> {
    match slice.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_json_u64_value(slice: &str) -> Option<u64> {
    slice.trim().parse::<u64>().ok()
}

/// 供离线单元测试使用的内存发布源桩。
#[derive(Debug, Default, Clone)]
pub struct MemoryReleaseSource {
    releases: Vec<ReleaseMetadata>,
    assets: BTreeMap<String, Vec<u8>>,
    forced_errors: BTreeMap<String, String>,
}

impl MemoryReleaseSource {
    /// 创建空的内存发布源桩。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一条发布元数据记录。
    #[must_use]
    pub fn with_release(mut self, release: ReleaseMetadata) -> Self {
        self.releases.push(release);
        self
    }

    /// 注册指定 URL 对应的静态下载字节内容。
    #[must_use]
    pub fn with_asset(mut self, url: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        self.assets.insert(url.into(), bytes.into());
        self
    }

    /// 为指定 URL 注入确定的下载错误（用于测试网络故障分支）。
    #[must_use]
    pub fn with_download_error(mut self, url: impl Into<String>, error: impl Into<String>) -> Self {
        self.forced_errors.insert(url.into(), error.into());
        self
    }
}

impl ReleaseSource for MemoryReleaseSource {
    fn list_releases(&self, _repo: &str) -> UpdateResult<Vec<ReleaseMetadata>> {
        Ok(self.releases.clone())
    }

    fn download_bytes(&self, url: &str) -> UpdateResult<Vec<u8>> {
        if let Some(err) = self.forced_errors.get(url) {
            return Err(UpdateError::Transport(err.clone()));
        }
        self.assets
            .get(url)
            .cloned()
            .ok_or_else(|| UpdateError::Transport(format!("404 not found in memory source: {url}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_releases_json_with_assets_and_skips_drafts() {
        let json = r#"[
            {
                "tag_name": "v0.4.0-draft",
                "prerelease": false,
                "draft": true,
                "assets": [
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/pengjiaxusz/demo/releases/download/v0.4.0-draft/update-manifest-linux-x64.json",
                        "size": 1024
                    }
                ]
            },
            {
                "tag_name": "v0.3.0-rc.1",
                "prerelease": true,
                "draft": false,
                "body": "Release note mentions \"draft\": true and \"name\": \"fake\"",
                "author": {"login": "bot", "name": "release-bot"},
                "assets": [
                    {
                        "name": "update-manifest-windows-x64.json",
                        "browser_download_url": "https://github.com/pengjiaxusz/demo/releases/download/v0.3.0-rc.1/update-manifest-windows-x64.json",
                        "size": 2048,
                        "uploader": {"login": "ci", "name": "not-an-asset"}
                    }
                ]
            },
            {
                "tag_name": "v0.2.1",
                "prerelease": false,
                "draft": false,
                "assets": [
                    {
                        "name": "update-manifest-windows-x64.json",
                        "browser_download_url": "https://github.com/pengjiaxusz/demo/releases/download/v0.2.1/update-manifest-windows-x64.json",
                        "size": 1500
                    },
                    {
                        "name": "update-manifest-linux-x64.json",
                        "browser_download_url": "https://github.com/pengjiaxusz/demo/releases/download/v0.2.1/update-manifest-linux-x64.json",
                        "size": 1600
                    }
                ]
            }
        ]"#;
        let releases =
            parse_github_releases_json("pengjiaxusz/demo", json).expect("parse releases");
        assert_eq!(releases.len(), 2);

        assert_eq!(releases[0].tag, "v0.3.0-rc.1");
        assert!(releases[0].prerelease);
        assert!(!releases[0].draft);
        assert_eq!(releases[0].assets.len(), 1);
        assert_eq!(
            releases[0].assets[0].name,
            "update-manifest-windows-x64.json"
        );
        assert_eq!(releases[0].assets[0].size, 2048);
        assert!(releases[0].has_asset("update-manifest-windows-x64.json"));
        assert!(!releases[0].has_asset("update-manifest-linux-x64.json"));

        assert_eq!(releases[1].tag, "v0.2.1");
        assert!(!releases[1].prerelease);
        assert_eq!(releases[1].assets.len(), 2);
        assert!(releases[1].has_all_assets(&[
            "update-manifest-windows-x64.json",
            "update-manifest-linux-x64.json",
        ]));
    }

    #[test]
    fn parse_github_releases_json_rejects_invalid_and_hijacked_responses() {
        assert!(
            parse_github_releases_json("unbound-ui/demo", "[]")
                .expect("empty array is valid")
                .is_empty()
        );
        assert!(matches!(
            parse_github_releases_json("unbound-ui/demo", "   "),
            Err(UpdateError::InvalidManifest(_))
        ));
        assert!(matches!(
            parse_github_releases_json(
                "unbound-ui/demo",
                "<!DOCTYPE html><html><body>Captive Portal</body></html>"
            ),
            Err(UpdateError::InvalidManifest(_))
        ));
        let rate_err = parse_github_releases_json(
            "unbound-ui/demo",
            r#"{"message":"API rate limit exceeded","documentation_url":"https://docs.github.com"}"#,
        )
        .expect_err("rate limit object must fail");
        assert!(rate_err.to_string().contains("API rate limit exceeded"));
        assert!(matches!(
            parse_github_releases_json("unbound-ui/demo", "Bad Gateway"),
            Err(UpdateError::InvalidManifest(_))
        ));
        assert!(matches!(
            parse_github_releases_json("unbound-ui/demo", r#"[{"tag_name":"v1.0.0""#),
            Err(UpdateError::InvalidManifest(_))
        ));
        assert!(matches!(
            parse_github_releases_json("unbound-ui/demo", r#"["not-an-object"]"#),
            Err(UpdateError::InvalidManifest(_))
        ));
        assert!(matches!(
            parse_github_releases_json("unbound-ui/demo", "[] trailing"),
            Err(UpdateError::InvalidManifest(_))
        ));
    }
}
