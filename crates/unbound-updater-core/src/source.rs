use std::borrow::Cow;
use std::collections::BTreeMap;
use std::process::Command;

use crate::error::{UpdateError, UpdateResult};
use crate::version::{ReleaseChannel, SemVer, VersionPolicy, normalize_tag};

pub const MAX_RELEASES_JSON_BYTES: usize = 8 * 1024 * 1024;

pub const MAX_RELEASES_PER_RESPONSE: usize = 256;

pub const MAX_ASSETS_PER_RELEASE: usize = 512;

const MAX_JSON_SCAN_DEPTH: usize = 64;

const MAX_JSON_STRING_BYTES: usize = 256 * 1024;

const MAX_CURL_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

const MAX_CURL_REDIRECTS: &str = "10";

fn validate_github_repo(repo: &str) -> UpdateResult<()> {
    let trimmed = repo.trim();
    if trimmed.is_empty() || trimmed.len() > 200 || trimmed != repo {
        return Err(UpdateError::Transport(format!(
            "invalid GitHub repository slug `{repo}`"
        )));
    }
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(UpdateError::Transport(format!(
            "GitHub repository slug must be `owner/repo`: `{repo}`"
        )));
    };
    if name.contains('/') || owner.is_empty() || name.is_empty() {
        return Err(UpdateError::Transport(format!(
            "GitHub repository slug must contain exactly two segments: `{repo}`"
        )));
    }
    let valid_segment = |seg: &str| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_segment(owner) || !valid_segment(name) {
        return Err(UpdateError::Transport(format!(
            "GitHub repository slug contains unsafe characters: `{repo}`"
        )));
    }
    Ok(())
}

fn validate_curl_user_agent(user_agent: &str) -> UpdateResult<()> {
    if user_agent.is_empty() || user_agent.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(UpdateError::Transport(String::from(
            "invalid User-Agent: must be non-empty without ASCII control characters",
        )));
    }
    Ok(())
}

fn validate_curl_url(url: &str) -> UpdateResult<&'static str> {
    if url.is_empty() || url.starts_with('-') || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(UpdateError::Transport(format!(
            "invalid download URL for curl: `{url}`"
        )));
    }
    let (rest, proto_redir) = if let Some(after) = url
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])
    {
        (after, "=https")
    } else if let Some(after) = url
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("http://"))
        .map(|_| &url[7..])
    {
        (after, "=http,https")
    } else {
        return Err(UpdateError::Transport(format!(
            "unsupported download URL scheme (expected http:// or https://): `{url}`"
        )));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(UpdateError::Transport(format!(
            "invalid download URL authority: `{url}`"
        )));
    }
    Ok(proto_redir)
}

fn is_https_github_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed
        .get(..19)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://github.com/"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

impl ReleaseAsset {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseMetadata {
    pub tag: String,
    pub version: SemVer,
    pub draft: bool,
    pub prerelease: bool,
    pub release_url: String,
    pub download_base_url: String,
    pub assets: Vec<ReleaseAsset>,
    pub release_notes: Option<String>,
}

impl ReleaseMetadata {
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
            release_notes: None,
        })
    }

    #[must_use]
    pub const fn with_draft(mut self, draft: bool) -> Self {
        self.draft = draft;
        self
    }

    #[must_use]
    pub fn with_assets(mut self, assets: Vec<ReleaseAsset>) -> Self {
        self.assets = assets;
        self
    }

    #[must_use]
    pub fn with_asset(mut self, asset: ReleaseAsset) -> Self {
        self.assets.push(asset);
        self
    }

    #[must_use]
    pub fn with_release_notes(mut self, release_notes: Option<String>) -> Self {
        self.release_notes = release_notes.filter(|notes| !notes.trim().is_empty());
        self
    }

    #[must_use]
    pub fn has_asset(&self, asset_name: &str) -> bool {
        self.assets.iter().any(|asset| asset.name == asset_name)
    }

    #[must_use]
    pub fn has_all_assets(&self, required_assets: &[&str]) -> bool {
        required_assets
            .iter()
            .all(|required| self.has_asset(required))
    }

    #[must_use]
    pub fn find_asset(&self, asset_name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == asset_name)
    }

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

pub trait ReleaseSource {
    fn list_releases(&self, repo: &str) -> UpdateResult<Vec<ReleaseMetadata>>;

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

    fn download_bytes(&self, url: &str) -> UpdateResult<Vec<u8>>;
}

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

#[derive(Debug, Clone)]
pub struct GitHubReleaseSource {
    pub user_agent: String,
    pub connect_timeout_secs: u64,
    pub metadata_timeout_secs: u64,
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
    #[must_use]
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    fn fetch_latest_stable_via_redirect(&self, repo: &str) -> Option<ReleaseMetadata> {
        validate_github_repo(repo).ok()?;
        validate_curl_user_agent(&self.user_agent).ok()?;
        let latest_url = format!("https://github.com/{repo}/releases/latest");
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let connect_timeout = self.connect_timeout_secs.to_string();
        let max_time = self.metadata_timeout_secs.to_string();

        let output = Command::new(curl_bin)
            .args([
                "-fsSLI",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-redirs",
                MAX_CURL_REDIRECTS,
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
                "--",
                &latest_url,
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let final_url = String::from_utf8_lossy(&output.stdout);
        if !is_https_github_url(&final_url) {
            return None;
        }
        let tag = extract_tag_from_redirect_url(&final_url)?;
        ReleaseMetadata::github(repo, &tag, false).ok()
    }
}

impl ReleaseSource for GitHubReleaseSource {
    fn list_releases(&self, repo: &str) -> UpdateResult<Vec<ReleaseMetadata>> {
        validate_github_repo(repo)?;
        let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=20");
        let bytes = self.download_bytes(&api_url)?;
        if bytes.len() > MAX_RELEASES_JSON_BYTES {
            return Err(UpdateError::InvalidManifest(format!(
                "GitHub releases response size {} exceeds maximum allowed {MAX_RELEASES_JSON_BYTES} bytes",
                bytes.len()
            )));
        }
        let text = String::from_utf8_lossy(&bytes);
        parse_github_releases_json(repo, &text)
    }

    fn fetch_latest_release(
        &self,
        repo: &str,
        policy: &VersionPolicy,
    ) -> UpdateResult<ReleaseMetadata> {
        validate_github_repo(repo)?;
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
        let proto_redir = validate_curl_url(url)?;
        validate_curl_user_agent(&self.user_agent)?;
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let connect_timeout = self.connect_timeout_secs.to_string();
        let max_time = self.download_timeout_secs.to_string();
        let max_filesize = MAX_CURL_DOWNLOAD_BYTES.to_string();
        let output = Command::new(curl_bin)
            .args([
                "-fsSL",
                "--proto",
                "=http,https",
                "--proto-redir",
                proto_redir,
                "--max-redirs",
                MAX_CURL_REDIRECTS,
                "--max-filesize",
                &max_filesize,
                "--connect-timeout",
                &connect_timeout,
                "--max-time",
                &max_time,
                "-H",
                &format!("User-Agent: {}", self.user_agent),
                "--",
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
        if (output.stdout.len() as u64) > MAX_CURL_DOWNLOAD_BYTES {
            return Err(UpdateError::Transport(format!(
                "download response size {} exceeds maximum allowed {MAX_CURL_DOWNLOAD_BYTES} bytes",
                output.stdout.len()
            )));
        }
        Ok(output.stdout)
    }
}

pub fn parse_github_releases_json(repo: &str, json: &str) -> UpdateResult<Vec<ReleaseMetadata>> {
    if json.len() > MAX_RELEASES_JSON_BYTES {
        return Err(UpdateError::InvalidManifest(format!(
            "GitHub releases JSON size {} exceeds maximum allowed {MAX_RELEASES_JSON_BYTES} bytes",
            json.len()
        )));
    }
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
        let mut api_message: Option<String> = None;
        visit_top_level_object_fields(trimmed, |key, val_slice| {
            if key == "message" && api_message.is_none() {
                api_message = parse_json_string_value(val_slice);
            }
        });
        if let Some(message) = api_message {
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
    let mut results = Vec::new();
    if bytes.get(pos) == Some(&b']') {
        pos = skip_json_ws(bytes, pos + 1);
        if pos != bytes.len() {
            return Err(UpdateError::InvalidManifest(format!(
                "unexpected trailing content after GitHub releases JSON array at byte {pos}"
            )));
        }
        return Ok(results);
    }

    let mut release_count = 0usize;
    loop {
        if release_count >= MAX_RELEASES_PER_RESPONSE {
            return Err(UpdateError::InvalidManifest(format!(
                "GitHub releases count exceeds maximum allowed {MAX_RELEASES_PER_RESPONSE}"
            )));
        }
        if bytes.get(pos) != Some(&b'{') {
            return Err(UpdateError::InvalidManifest(format!(
                "expected release JSON object inside array at byte {pos}"
            )));
        }
        let Some(obj_end) = scan_json_value_end(bytes, pos) else {
            return Err(UpdateError::InvalidManifest(String::from(
                "unterminated or too deeply nested release JSON object in GitHub releases array",
            )));
        };
        release_count += 1;

        let obj = &trimmed[pos..obj_end];
        if let Some(meta) = parse_release_object(repo, obj)? {
            results.push(meta);
        }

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
                return Ok(results);
            }
            _ => {
                return Err(UpdateError::InvalidManifest(format!(
                    "expected ',' or ']' in GitHub releases JSON array at byte {pos}"
                )));
            }
        }
    }
}

fn parse_release_object(repo: &str, obj: &str) -> UpdateResult<Option<ReleaseMetadata>> {
    let mut tag_raw: Option<String> = None;
    let mut draft = false;
    let mut prerelease = false;
    let mut assets_slice: Option<&str> = None;
    let mut body: Option<String> = None;

    visit_top_level_object_fields(obj, |key, value_slice| match key.as_ref() {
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
        "body" => {
            body = parse_json_string_value(value_slice).and_then(truncate_release_notes);
        }
        "assets" => {
            assets_slice = Some(value_slice);
        }
        _ => {}
    });

    if draft {
        return Ok(None);
    }
    let Some(tag_raw) = tag_raw else {
        return Ok(None);
    };
    let Ok(meta) = ReleaseMetadata::github(repo, &tag_raw, prerelease) else {
        return Ok(None);
    };
    let assets = match assets_slice {
        Some(slice) => parse_github_release_assets_array(slice)?,
        None => Vec::new(),
    };
    Ok(Some(meta.with_assets(assets).with_release_notes(body)))
}

fn truncate_release_notes(raw: String) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let max_bytes = crate::manifest::MAX_RELEASE_NOTES_BYTES;
    if raw.len() <= max_bytes {
        return Some(raw);
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    Some(raw[..end].to_owned())
}

fn parse_github_release_assets_array(array_slice: &str) -> UpdateResult<Vec<ReleaseAsset>> {
    let trimmed = array_slice.trim();
    let bytes = trimmed.as_bytes();
    if bytes.first() != Some(&b'[') {
        return Ok(Vec::new());
    }

    let mut pos = skip_json_ws(bytes, 1);
    let mut assets = Vec::new();
    if bytes.get(pos) == Some(&b']') {
        return Ok(assets);
    }

    let mut asset_count = 0usize;
    loop {
        if bytes.get(pos) == Some(&b'{') {
            if asset_count >= MAX_ASSETS_PER_RELEASE {
                return Err(UpdateError::InvalidManifest(format!(
                    "GitHub release asset count exceeds maximum allowed {MAX_ASSETS_PER_RELEASE}"
                )));
            }
            let Some(obj_end) = scan_json_value_end(bytes, pos) else {
                return Err(UpdateError::InvalidManifest(String::from(
                    "unterminated or too deeply nested asset JSON object in GitHub release",
                )));
            };
            asset_count += 1;

            let obj = &trimmed[pos..obj_end];
            let mut name: Option<String> = None;
            let mut browser_download_url: Option<String> = None;
            let mut size: u64 = 0;

            visit_top_level_object_fields(obj, |key, value_slice| match key.as_ref() {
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
            });

            if let Some(name) = name
                && !name.is_empty()
            {
                assets.push(ReleaseAsset {
                    name,
                    browser_download_url: browser_download_url.unwrap_or_default(),
                    size,
                });
            }
            pos = obj_end;
        } else {
            let Some(val_end) = scan_json_value_end(bytes, pos) else {
                return Err(UpdateError::InvalidManifest(String::from(
                    "malformed element inside GitHub release assets array",
                )));
            };
            pos = val_end;
        }

        pos = skip_json_ws(bytes, pos);
        match bytes.get(pos) {
            Some(b',') => {
                pos = skip_json_ws(bytes, pos + 1);
            }
            Some(b']') => return Ok(assets),
            _ => {
                return Err(UpdateError::InvalidManifest(format!(
                    "expected ',' or ']' in GitHub release assets array at byte {pos}"
                )));
            }
        }
    }
}

fn visit_top_level_object_fields<'a, F>(obj: &'a str, mut visitor: F)
where
    F: FnMut(Cow<'a, str>, &'a str),
{
    let bytes = obj.as_bytes();
    let mut pos = skip_json_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        return;
    }
    pos += 1;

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

        let Some((key, next_pos)) = scan_json_string_cow(obj, pos) else {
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
        visitor(key, &obj[value_start..value_end]);
        pos = value_end;
    }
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

fn scan_json_string_cow(input: &str, start: usize) -> Option<(Cow<'_, str>, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }

    let content_start = start + 1;
    let mut pos = content_start;
    while let Some(&b) = bytes.get(pos) {
        if b == b'"' {
            if pos - content_start > MAX_JSON_STRING_BYTES {
                return None;
            }
            return Some((Cow::Borrowed(&input[content_start..pos]), pos + 1));
        }
        if b == b'\\' {
            break;
        }
        pos += 1;
    }

    let first_len = pos - content_start;
    if first_len > MAX_JSON_STRING_BYTES {
        return None;
    }
    let mut out = String::with_capacity(first_len);
    out.push_str(&input[content_start..pos]);

    while let Some(&b) = bytes.get(pos) {
        match b {
            b'"' => return Some((Cow::Owned(out), pos + 1)),
            b'\\' => {
                pos += 1;
                let &esc = bytes.get(pos)?;
                pos += 1;
                let decoded = match esc {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{0008}',
                    b'f' => '\u{000C}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let hex = input.get(pos..pos + 4)?;
                        pos += 4;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        if let Some(ch) = char::from_u32(code) {
                            ch
                        } else {
                            continue;
                        }
                    }
                    other => {
                        let ch_start = pos - 1;
                        let ch = input[ch_start..].chars().next()?;
                        pos = ch_start + ch.len_utf8();
                        let _ = other;
                        ch
                    }
                };
                if out.len().saturating_add(decoded.len_utf8()) > MAX_JSON_STRING_BYTES {
                    return None;
                }
                out.push(decoded);
            }
            _ => {
                let run_start = pos;
                pos += 1;
                while let Some(&next) = bytes.get(pos) {
                    if next == b'"' || next == b'\\' {
                        break;
                    }
                    pos += 1;
                }
                let chunk = &input[run_start..pos];
                if out.len().saturating_add(chunk.len()) > MAX_JSON_STRING_BYTES {
                    return None;
                }
                out.push_str(chunk);
            }
        }
    }
    None
}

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
                    b'{' | b'[' => {
                        depth += 1;
                        if depth > MAX_JSON_SCAN_DEPTH {
                            return None;
                        }
                    }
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
    scan_json_string_cow(trimmed, 0).map(|(decoded, _)| decoded.into_owned())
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

#[derive(Debug, Default, Clone)]
pub struct MemoryReleaseSource {
    releases: Vec<ReleaseMetadata>,
    assets: BTreeMap<String, Vec<u8>>,
    forced_errors: BTreeMap<String, String>,
}

impl MemoryReleaseSource {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_release(mut self, release: ReleaseMetadata) -> Self {
        self.releases.push(release);
        self
    }

    #[must_use]
    pub fn with_asset(mut self, url: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        self.assets.insert(url.into(), bytes.into());
        self
    }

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
    use std::fmt::Write as _;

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

    #[test]
    fn rejects_releases_json_exceeding_max_bytes() {
        let oversized = " ".repeat(MAX_RELEASES_JSON_BYTES + 1);
        let err = parse_github_releases_json("unbound-ui/demo", &oversized)
            .expect_err("oversized releases JSON must fail");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));
        assert!(err.to_string().contains("exceeds maximum allowed"));
    }

    #[test]
    fn enforces_max_releases_per_response_limit() {
        let build_releases = |count: usize| {
            let mut json = String::with_capacity(count * 36 + 2);
            json.push('[');
            for idx in 0..count {
                if idx > 0 {
                    json.push(',');
                }
                let _ = write!(
                    json,
                    "{{\"tag_name\":\"v1.0.{idx}\",\"draft\":false,\"prerelease\":false}}"
                );
            }
            json.push(']');
            json
        };

        let exact = parse_github_releases_json(
            "unbound-ui/demo",
            &build_releases(MAX_RELEASES_PER_RESPONSE),
        )
        .expect("exact MAX_RELEASES_PER_RESPONSE");
        assert_eq!(exact.len(), MAX_RELEASES_PER_RESPONSE);

        let err = parse_github_releases_json(
            "unbound-ui/demo",
            &build_releases(MAX_RELEASES_PER_RESPONSE + 1),
        )
        .expect_err("releases count over limit must fail");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));
        assert!(err.to_string().contains("releases count exceeds"));
    }

    #[test]
    fn enforces_max_assets_per_release_limit() {
        let build_release_with_assets = |asset_count: usize| {
            let mut json = String::with_capacity(asset_count * 64 + 64);
            json.push_str(
                "[{\"tag_name\":\"v1.0.0\",\"draft\":false,\"prerelease\":false,\"assets\":[",
            );
            for idx in 0..asset_count {
                if idx > 0 {
                    json.push(',');
                }
                let _ = write!(
                    json,
                    "{{\"name\":\"a{idx}.bin\",\"browser_download_url\":\"https://example.com/a{idx}.bin\",\"size\":{idx}}}"
                );
            }
            json.push_str("]}]");
            json
        };

        let exact = parse_github_releases_json(
            "unbound-ui/demo",
            &build_release_with_assets(MAX_ASSETS_PER_RELEASE),
        )
        .expect("exact MAX_ASSETS_PER_RELEASE");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].assets.len(), MAX_ASSETS_PER_RELEASE);

        let err = parse_github_releases_json(
            "unbound-ui/demo",
            &build_release_with_assets(MAX_ASSETS_PER_RELEASE + 1),
        )
        .expect_err("assets count over limit must fail");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));
        assert!(err.to_string().contains("asset count exceeds"));
    }

    #[test]
    fn rejects_deeply_nested_releases_json_and_decodes_escapes() {
        let nested = format!(
            "[{{\"tag_name\":\"v1.0.0\",\"extra\":{}{}}}]",
            "[".repeat(MAX_JSON_SCAN_DEPTH + 1),
            "]".repeat(MAX_JSON_SCAN_DEPTH + 1)
        );
        let err = parse_github_releases_json("unbound-ui/demo", &nested)
            .expect_err("deeply nested release object must fail");
        assert!(matches!(err, UpdateError::InvalidManifest(_)));

        let escaped = r#"[{
            "tag\u005fname": "v1.2.3",
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": "app\u002dlinux.tar.gz",
                "browser_download_url": "https:\/\/example.com\/app-linux.tar.gz",
                "size": 42
            }]
        }]"#;
        let releases =
            parse_github_releases_json("unbound-ui/demo", escaped).expect("escaped release");
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].tag, "v1.2.3");
        assert_eq!(releases[0].assets[0].name, "app-linux.tar.gz");
        assert_eq!(
            releases[0].assets[0].browser_download_url,
            "https://example.com/app-linux.tar.gz"
        );
    }

    #[test]
    fn validate_github_repo_rejects_traversal_query_and_invalid_slugs() {
        assert!(validate_github_repo("unbound-ui/unbound-updater").is_ok());
        assert!(validate_github_repo("org.name/repo_1-2.3").is_ok());

        for bad in [
            "",
            "single-segment",
            "owner/repo/extra",
            "../evil",
            "owner/..",
            "owner/repo?per_page=1",
            "owner/repo#frag",
            "owner/repo@evil",
            "owner/repo\n",
            " owner/repo",
        ] {
            assert!(
                validate_github_repo(bad).is_err(),
                "expected invalid repo slug `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn validate_curl_url_and_user_agent_reject_injection_and_unsafe_schemes() {
        assert_eq!(
            validate_curl_url("https://github.com/org/repo/releases/download/v1/app.zip").unwrap(),
            "=https"
        );
        assert_eq!(
            validate_curl_url("http://127.0.0.1:8080/app.zip").unwrap(),
            "=http,https"
        );

        for bad_url in [
            "",
            "-K",
            "--config=/etc/passwd",
            "file:///etc/passwd",
            "gopher://127.0.0.1:6379/_INFO",
            "https://user:pass@github.com/a",
            "https://github.com/a\r\nX-Injected: 1",
            "https://github.com/a b",
            "https:///missing-host",
        ] {
            assert!(
                validate_curl_url(bad_url).is_err(),
                "expected unsafe curl URL `{bad_url}` to be rejected"
            );
        }

        assert!(validate_curl_user_agent("unbound-updater/1.0").is_ok());
        assert!(validate_curl_user_agent("").is_err());
        assert!(validate_curl_user_agent("ua\r\nX-Bad: 1").is_err());
        assert!(validate_curl_user_agent("ua\0nul").is_err());

        assert!(is_https_github_url(
            "https://github.com/unbound-ui/unbound-updater/releases/tag/v1.0.0"
        ));
        assert!(!is_https_github_url(
            "http://github.com/unbound-ui/unbound-updater/releases/tag/v1.0.0"
        ));
        assert!(!is_https_github_url(
            "https://evil.example/releases/tag/v1.0.0"
        ));
    }
}
