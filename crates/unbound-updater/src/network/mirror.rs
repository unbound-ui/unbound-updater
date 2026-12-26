use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;

pub const BUILTIN_GITHUB_MIRROR_ID_PREFIX: &str = "builtin-github-";

pub const BUILTIN_GITHUB_MATCH_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "raw.githubusercontent.com",
];

pub const BUILTIN_GITHUB_RELEASE_MATCH_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub const DEFAULT_GITHUB_PROBE_ORIGIN_URL: &str =
    "https://raw.githubusercontent.com/github/gitignore/main/README.md";

pub const DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL: &str =
    "https://github.com/octocat/Hello-World/archive/refs/heads/master.zip";

pub const ENV_REGION_HINT: &str = "UNBOUND_UI_REGION_HINT";

pub const DEFAULT_MIRROR_RACE_TTL_SECS: u64 = 6 * 3600;

pub const DEFAULT_ORIGIN_FAST_THRESHOLD_MS: u64 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRoutingMode {
    #[default]
    Auto,
    DirectOnly,
    MirrorFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalRegionHint {
    ChinaMainland,
    Global,
}

#[must_use]
pub fn classify_region_from_signals(
    env_override: Option<&str>,
    locales: &[&str],
    tz_hint: Option<&str>,
) -> LocalRegionHint {
    if let Some(raw) = env_override {
        let norm = raw.trim().to_ascii_lowercase();
        if matches!(
            norm.as_str(),
            "cn" | "china" | "zh-cn" | "zh_cn" | "mainland"
        ) {
            return LocalRegionHint::ChinaMainland;
        }
        if matches!(norm.as_str(), "global" | "overseas" | "direct" | "intl") {
            return LocalRegionHint::Global;
        }
    }

    for raw_locale in locales {
        let norm = raw_locale.trim().to_ascii_lowercase().replace('-', "_");
        if norm.is_empty() || norm == "c" || norm == "posix" || norm.starts_with("c.") {
            continue;
        }
        let base = norm.split(['.', '@']).next().unwrap_or("");
        if base.is_empty() {
            continue;
        }
        if base == "zh_cn" || base == "zh_hans_cn" || base.starts_with("zh_cn_") {
            return LocalRegionHint::ChinaMainland;
        }
    }

    if let Some(raw_tz) = tz_hint {
        let norm = raw_tz.trim().to_ascii_lowercase();
        if norm.contains("asia/shanghai")
            || norm.contains("asia/chongqing")
            || norm.contains("asia/urumqi")
            || norm.contains("asia/harbin")
            || norm == "prc"
            || norm == "cst-8"
            || norm.contains("china standard time")
        {
            return LocalRegionHint::ChinaMainland;
        }
    }

    LocalRegionHint::Global
}

#[must_use]
pub fn detect_local_region_hint() -> LocalRegionHint {
    let env_override = std::env::var(ENV_REGION_HINT).ok();
    let locale_vars: Vec<String> = ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .collect();
    let locale_refs: Vec<&str> = locale_vars.iter().map(String::as_str).collect();
    let tz_hint = detect_local_timezone_name();
    classify_region_from_signals(env_override.as_deref(), &locale_refs, tz_hint.as_deref())
}

fn detect_local_timezone_name() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let trimmed = tz.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    #[cfg(unix)]
    {
        if let Ok(link) = std::fs::read_link("/etc/localtime") {
            let s = link.to_string_lossy();
            if !s.is_empty() {
                return Some(s.into_owned());
            }
        }
        if let Ok(content) = std::fs::read_to_string("/etc/timezone") {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRaceMeasurement {
    pub rule_id: Option<String>,
    pub reachable: bool,
    pub ttfb_ms: Option<u64>,
    pub throughput_bps: u64,
    pub supports_range: bool,
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct MirrorRaceCacheEntry {
    pub ranked_ids: Vec<Option<String>>,
    pub origin_fast: bool,
    pub measured_at: Instant,
    pub outcomes: Vec<MirrorRaceMeasurement>,
}

#[derive(Debug, Clone)]
pub struct MirrorRaceCache {
    entries: HashMap<String, MirrorRaceCacheEntry>,
    ttl: Duration,
}

impl Default for MirrorRaceCache {
    fn default() -> Self {
        Self::new(Duration::from_secs(DEFAULT_MIRROR_RACE_TTL_SECS))
    }
}

impl MirrorRaceCache {
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
        }
    }

    #[must_use]
    pub const fn ttl(&self) -> Duration {
        self.ttl
    }

    #[must_use]
    pub fn get(&self, bucket: &str) -> Option<&MirrorRaceCacheEntry> {
        self.get_at(bucket, Instant::now())
    }

    #[must_use]
    pub fn get_at(&self, bucket: &str, now: Instant) -> Option<&MirrorRaceCacheEntry> {
        let entry = self.entries.get(bucket)?;
        if now.saturating_duration_since(entry.measured_at) < self.ttl {
            Some(entry)
        } else {
            None
        }
    }

    pub fn insert(&mut self, bucket: impl Into<String>, outcomes: Vec<MirrorRaceMeasurement>) {
        self.insert_at(bucket, outcomes, Instant::now());
    }

    pub fn insert_at(
        &mut self,
        bucket: impl Into<String>,
        outcomes: Vec<MirrorRaceMeasurement>,
        now: Instant,
    ) {
        let (ranked_ids, origin_fast) = rank_race_measurements(&outcomes);
        self.entries.insert(
            bucket.into(),
            MirrorRaceCacheEntry {
                ranked_ids,
                origin_fast,
                measured_at: now,
                outcomes,
            },
        );
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[must_use]
pub fn rank_race_measurements(outcomes: &[MirrorRaceMeasurement]) -> (Vec<Option<String>>, bool) {
    let origin_fast = outcomes.iter().any(|m| {
        m.rule_id.is_none()
            && m.reachable
            && m.ttfb_ms
                .is_some_and(|ms| ms < DEFAULT_ORIGIN_FAST_THRESHOLD_MS)
    });

    let mut reachable: Vec<&MirrorRaceMeasurement> =
        outcomes.iter().filter(|m| m.reachable).collect();

    reachable.sort_by(|a, b| {
        let a_fast_origin = origin_fast && a.rule_id.is_none();
        let b_fast_origin = origin_fast && b.rule_id.is_none();
        b_fast_origin
            .cmp(&a_fast_origin)
            .then_with(|| b.supports_range.cmp(&a.supports_range))
            .then_with(|| b.throughput_bps.cmp(&a.throughput_bps))
            .then_with(|| {
                a.ttfb_ms
                    .unwrap_or(u64::MAX)
                    .cmp(&b.ttfb_ms.unwrap_or(u64::MAX))
            })
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });

    let ranked = reachable.into_iter().map(|m| m.rule_id.clone()).collect();
    (ranked, origin_fast)
}

pub const DEFAULT_MIRROR_FAILURE_THRESHOLD: u32 = 2;

pub const DEFAULT_MIRROR_COOLDOWN_SECS: u64 = 300;

pub const SUPPORTED_PATH_TEMPLATE_PLACEHOLDERS: &[&str] = &[
    "url",
    "url_no_scheme",
    "scheme",
    "host",
    "path",
    "path_trim",
    "query",
    "path_and_query",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRuleMode {
    #[default]
    PrefixWrap,
    HostReplace,
    PathTemplate,
}

impl MirrorRuleMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrefixWrap => "prefix_wrap",
            Self::HostReplace => "host_replace",
            Self::PathTemplate => "path_template",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRuleValidationField {
    Name,
    MatchPatterns,
    Target,
    Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRuleValidationCode {
    EmptyTarget,
    EmptyMatchPatterns,
    InvalidTargetUrl,
    UnsupportedScheme,
    MissingHost,
    UnbalancedTemplateBraces,
    EmptyTemplatePlaceholder,
    UnknownTemplatePlaceholder,
    MissingTemplatePlaceholder,
    InvalidExpandedTemplateUrl,
    NoRewriteEffect,
    InvalidSampleUrl,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorRuleValidationError {
    pub field: MirrorRuleValidationField,
    pub code: MirrorRuleValidationCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl MirrorRuleValidationError {
    #[must_use]
    pub fn new(
        field: MirrorRuleValidationField,
        code: MirrorRuleValidationCode,
        message: impl Into<String>,
    ) -> Self {
        Self {
            field,
            code,
            message: message.into(),
            detail: None,
        }
    }

    #[must_use]
    pub fn with_detail(
        field: MirrorRuleValidationField,
        code: MirrorRuleValidationCode,
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            field,
            code,
            message: message.into(),
            detail: Some(detail.into()),
        }
    }
}

impl fmt::Display for MirrorRuleValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MirrorRuleValidationError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorPresetCategory {
    GitHubReleases,
    GitHubRaw,
    HuggingFace,
    PyPi,
    CratesIo,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSourcePreset {
    pub preset_id: &'static str,
    pub category: MirrorPresetCategory,
    pub label: &'static str,
    pub description: &'static str,
    pub sample_origin_url: &'static str,
    pub is_skeleton: bool,
    pub rule: UrlMirrorRule,
}

impl MirrorSourcePreset {
    #[must_use]
    pub fn instantiate_rule(&self, existing_ids: &HashSet<String>, priority: i32) -> UrlMirrorRule {
        let mut rule = self.rule.clone();
        rule.priority = priority;
        if existing_ids.contains(&rule.id) {
            let base = rule.id.clone();
            let mut suffix = 2u32;
            loop {
                let candidate = format!("{base}-{suffix}");
                if !existing_ids.contains(&candidate) {
                    rule.id = candidate;
                    break;
                }
                suffix = suffix.saturating_add(1);
            }
        }
        rule
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateToken<'a> {
    Literal(&'a str),
    Placeholder(&'a str),
}

fn parse_path_template_tokens(
    template: &str,
) -> Result<Vec<TemplateToken<'_>>, MirrorRuleValidationError> {
    let mut tokens = Vec::new();
    let mut literal_start = 0usize;
    let bytes = template.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        match bytes[idx] {
            b'{' => {
                if idx > literal_start {
                    tokens.push(TemplateToken::Literal(&template[literal_start..idx]));
                }
                let name_start = idx + 1;
                let Some(rel_end) = template[name_start..].find(['{', '}']) else {
                    return Err(MirrorRuleValidationError::new(
                        MirrorRuleValidationField::Target,
                        MirrorRuleValidationCode::UnbalancedTemplateBraces,
                        "Path template has an unclosed `{` placeholder.",
                    ));
                };
                let end_idx = name_start + rel_end;
                if bytes[end_idx] == b'{' {
                    return Err(MirrorRuleValidationError::new(
                        MirrorRuleValidationField::Target,
                        MirrorRuleValidationCode::UnbalancedTemplateBraces,
                        "Path template contains nested or unclosed `{` braces.",
                    ));
                }
                let name = template[name_start..end_idx].trim();
                if name.is_empty() {
                    return Err(MirrorRuleValidationError::new(
                        MirrorRuleValidationField::Target,
                        MirrorRuleValidationCode::EmptyTemplatePlaceholder,
                        "Path template contains an empty `{}` placeholder.",
                    ));
                }
                if !SUPPORTED_PATH_TEMPLATE_PLACEHOLDERS.contains(&name) {
                    return Err(MirrorRuleValidationError::with_detail(
                        MirrorRuleValidationField::Target,
                        MirrorRuleValidationCode::UnknownTemplatePlaceholder,
                        format!(
                            "Unknown path template placeholder `{{{name}}}`. Supported placeholders: {{url}}, {{url_no_scheme}}, {{scheme}}, {{host}}, {{path}}, {{path_trim}}, {{query}}, {{path_and_query}}."
                        ),
                        name,
                    ));
                }
                tokens.push(TemplateToken::Placeholder(name));
                idx = end_idx + 1;
                literal_start = idx;
            }
            b'}' => {
                return Err(MirrorRuleValidationError::new(
                    MirrorRuleValidationField::Target,
                    MirrorRuleValidationCode::UnbalancedTemplateBraces,
                    "Path template contains an unmatched `}` brace.",
                ));
            }
            _ => {
                idx += 1;
            }
        }
    }

    if literal_start < template.len() {
        tokens.push(TemplateToken::Literal(&template[literal_start..]));
    }

    Ok(tokens)
}

pub fn expand_path_template(
    template: &str,
    origin: &Url,
) -> Result<Url, MirrorRuleValidationError> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return Err(MirrorRuleValidationError::new(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::EmptyTarget,
            "Mirror target template must not be empty.",
        ));
    }

    let tokens = parse_path_template_tokens(trimmed)?;
    let has_placeholder = tokens
        .iter()
        .any(|tok| matches!(tok, TemplateToken::Placeholder(_)));
    if !has_placeholder {
        return Err(MirrorRuleValidationError::new(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::MissingTemplatePlaceholder,
            "Path template must include at least one placeholder such as {url}, {host}, or {path}.",
        ));
    }

    let origin_str = origin.as_str();
    let url_no_scheme = origin_str
        .split_once("://")
        .map_or(origin_str, |(_, rest)| rest);
    let host_with_port = match (origin.host_str(), origin.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => String::new(),
    };
    let origin_path = origin.path();
    let path_trim = origin_path.trim_start_matches('/');
    let origin_query = origin.query().unwrap_or("");
    let path_and_query = if origin_query.is_empty() {
        origin_path.to_string()
    } else {
        format!("{origin_path}?{origin_query}")
    };

    let mut consumes_query = false;
    let mut out = String::with_capacity(trimmed.len() + origin_str.len());
    for token in &tokens {
        match token {
            TemplateToken::Literal(lit) => out.push_str(lit),
            TemplateToken::Placeholder(name) => match *name {
                "url" => {
                    consumes_query = true;
                    out.push_str(origin_str);
                }
                "url_no_scheme" => {
                    consumes_query = true;
                    out.push_str(url_no_scheme);
                }
                "scheme" => out.push_str(origin.scheme()),
                "host" => out.push_str(&host_with_port),
                "path" => {
                    if out.ends_with('/') && origin_path.starts_with('/') {
                        out.push_str(path_trim);
                    } else {
                        out.push_str(origin_path);
                    }
                }
                "path_trim" => out.push_str(path_trim),
                "query" => {
                    consumes_query = true;
                    if origin_query.is_empty() {
                        if out.ends_with('?') || out.ends_with('&') {
                            out.pop();
                        }
                    } else {
                        out.push_str(origin_query);
                    }
                }
                "path_and_query" => {
                    consumes_query = true;
                    if out.ends_with('/') && path_and_query.starts_with('/') {
                        out.push_str(path_and_query.trim_start_matches('/'));
                    } else {
                        out.push_str(&path_and_query);
                    }
                }
                _ => {
                    return Err(MirrorRuleValidationError::with_detail(
                        MirrorRuleValidationField::Target,
                        MirrorRuleValidationCode::UnknownTemplatePlaceholder,
                        format!("Unknown path template placeholder `{{{name}}}`."),
                        *name,
                    ));
                }
            },
        }
    }

    let mut expanded = Url::parse(&out).map_err(|_| {
        MirrorRuleValidationError::new(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::InvalidExpandedTemplateUrl,
            "Expanded path template does not form a valid http(s) URL.",
        )
    })?;

    if !matches!(expanded.scheme(), "http" | "https") {
        return Err(MirrorRuleValidationError::with_detail(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::UnsupportedScheme,
            format!(
                "Mirror target scheme `{}` is not supported; use http:// or https://.",
                expanded.scheme()
            ),
            expanded.scheme(),
        ));
    }
    if expanded.host_str().is_none() {
        return Err(MirrorRuleValidationError::new(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::MissingHost,
            "Expanded path template URL must include a valid host.",
        ));
    }

    if !consumes_query && expanded.query().is_none() && origin.query().is_some() {
        expanded.set_query(origin.query());
    }
    if expanded.fragment().is_none() && origin.fragment().is_some() && !consumes_query {
        expanded.set_fragment(origin.fragment());
    }

    Ok(expanded)
}

pub fn validate_path_template(
    template: &str,
    require_https: bool,
) -> Result<(), MirrorRuleValidationError> {
    let sample =
        Url::parse("https://origin.example.com/org/repo/v1/app.zip?sig=1").map_err(|_| {
            MirrorRuleValidationError::new(
                MirrorRuleValidationField::Target,
                MirrorRuleValidationCode::InvalidSampleUrl,
                "Internal sample URL failed to parse.",
            )
        })?;
    let expanded = expand_path_template(template, &sample)?;
    if require_https && !expanded.scheme().eq_ignore_ascii_case("https") {
        return Err(MirrorRuleValidationError::with_detail(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::UnsupportedScheme,
            "Built-in mirror rules must use https:// targets.",
            expanded.scheme(),
        ));
    }
    Ok(())
}

pub fn validate_mirror_target(
    mode: MirrorRuleMode,
    target: &str,
    require_https: bool,
) -> Result<(), MirrorRuleValidationError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(MirrorRuleValidationError::new(
            MirrorRuleValidationField::Target,
            MirrorRuleValidationCode::EmptyTarget,
            "Mirror target URL or template must not be empty.",
        ));
    }

    match mode {
        MirrorRuleMode::PrefixWrap | MirrorRuleMode::HostReplace => {
            let parsed = Url::parse(trimmed).map_err(|_| {
                MirrorRuleValidationError::new(
                    MirrorRuleValidationField::Target,
                    MirrorRuleValidationCode::InvalidTargetUrl,
                    "Mirror target must be a valid http:// or https:// URL.",
                )
            })?;
            if require_https {
                if !parsed.scheme().eq_ignore_ascii_case("https") {
                    return Err(MirrorRuleValidationError::with_detail(
                        MirrorRuleValidationField::Target,
                        MirrorRuleValidationCode::UnsupportedScheme,
                        "Built-in mirror rules must use https:// targets.",
                        parsed.scheme(),
                    ));
                }
            } else if !matches!(parsed.scheme(), "http" | "https") {
                return Err(MirrorRuleValidationError::with_detail(
                    MirrorRuleValidationField::Target,
                    MirrorRuleValidationCode::UnsupportedScheme,
                    format!(
                        "Mirror target scheme `{}` is not supported; use http:// or https://.",
                        parsed.scheme()
                    ),
                    parsed.scheme(),
                ));
            }
            if parsed.host_str().is_none() {
                return Err(MirrorRuleValidationError::new(
                    MirrorRuleValidationField::Target,
                    MirrorRuleValidationCode::MissingHost,
                    "Mirror target URL must include a valid host.",
                ));
            }
            Ok(())
        }
        MirrorRuleMode::PathTemplate => validate_path_template(trimmed, require_https),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlMirrorRule {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: MirrorRuleMode,
    #[serde(default)]
    pub match_patterns: Vec<String>,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub bypass_proxy: bool,
    #[serde(default = "default_true")]
    pub fallback_to_origin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_latency_ms: Option<u64>,
    #[serde(default)]
    pub builtin: bool,
}

const fn default_true() -> bool {
    true
}

fn is_github_probe_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    BUILTIN_GITHUB_MATCH_HOSTS.iter().any(|gh| lower == *gh) || lower == "githubusercontent.com"
}

impl UrlMirrorRule {
    #[must_use]
    pub fn builtin_github_mirrors() -> Vec<Self> {
        let full_patterns: Vec<String> = BUILTIN_GITHUB_MATCH_HOSTS
            .iter()
            .map(|host| String::from(*host))
            .collect();
        let release_patterns: Vec<String> = BUILTIN_GITHUB_RELEASE_MATCH_HOSTS
            .iter()
            .map(|host| String::from(*host))
            .collect();

        vec![
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}gh-proxy-hk"),
                name: String::from("GitHub Mirror (HK Direct · gh-proxy.org)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: full_patterns.clone(),
                target: String::from("https://hk.gh-proxy.org/"),
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}gh-proxy-v4"),
                name: String::from("GitHub Mirror (IPv4 Direct · gh-proxy.org)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: full_patterns.clone(),
                target: String::from("https://v4.gh-proxy.org/"),
                priority: 12,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}gh-proxy-v6"),
                name: String::from("GitHub Mirror (IPv6 Direct · gh-proxy.org)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: full_patterns.clone(),
                target: String::from("https://v6.gh-proxy.org/"),
                priority: 15,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}gh-proxy-edgeone"),
                name: String::from("GitHub Mirror (EdgeOne · gh-proxy.org)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: release_patterns,
                target: String::from("https://edgeone.gh-proxy.org/"),
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}gh-proxy-cdn"),
                name: String::from("GitHub Mirror (Fastly · gh-proxy.org)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: full_patterns.clone(),
                target: String::from("https://cdn.gh-proxy.org/"),
                priority: 30,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}gh-proxy"),
                name: String::from("GitHub Mirror (Cloudflare · gh-proxy.org)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: full_patterns.clone(),
                target: String::from("https://gh-proxy.org/"),
                priority: 50,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
            Self {
                id: format!("{BUILTIN_GITHUB_MIRROR_ID_PREFIX}ghfast"),
                name: String::from("GitHub Mirror (ghfast.top)"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: full_patterns,
                target: String::from("https://ghfast.top/"),
                priority: 90,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: true,
            },
        ]
    }

    #[must_use]
    pub fn is_builtin_github_mirror(&self) -> bool {
        self.builtin || self.id.starts_with(BUILTIN_GITHUB_MIRROR_ID_PREFIX)
    }

    #[must_use]
    pub fn common_source_skeletons() -> Vec<Self> {
        vec![
            Self {
                id: String::from("skeleton-github-releases"),
                name: String::from("GitHub Releases Mirror"),
                enabled: false,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![
                    String::from("github.com"),
                    String::from("objects.githubusercontent.com"),
                    String::from("release-assets.githubusercontent.com"),
                ],
                target: String::new(),
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            Self {
                id: String::from("skeleton-github-raw"),
                name: String::from("GitHub Raw Assets Mirror"),
                enabled: false,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("raw.githubusercontent.com")],
                target: String::new(),
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            Self {
                id: String::from("skeleton-huggingface"),
                name: String::from("HuggingFace Mirror"),
                enabled: false,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![
                    String::from("huggingface.co"),
                    String::from("*.huggingface.co"),
                ],
                target: String::new(),
                priority: 30,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            Self {
                id: String::from("skeleton-pypi"),
                name: String::from("PyPI Mirror"),
                enabled: false,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![
                    String::from("pypi.org"),
                    String::from("files.pythonhosted.org"),
                ],
                target: String::new(),
                priority: 40,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            Self {
                id: String::from("skeleton-crates-io"),
                name: String::from("Crates.io Mirror"),
                enabled: false,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("crates.io"), String::from("static.crates.io")],
                target: String::new(),
                priority: 50,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            Self {
                id: String::from("skeleton-path-template"),
                name: String::from("Custom Path Template Mirror"),
                enabled: false,
                mode: MirrorRuleMode::PathTemplate,
                match_patterns: vec![String::from("github.com")],
                target: String::new(),
                priority: 60,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            Self {
                id: String::from("skeleton-generic-https"),
                name: String::from("Custom HTTPS Mirror"),
                enabled: false,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("https://")],
                target: String::new(),
                priority: 70,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        ]
    }

    #[must_use]
    pub fn multi_source_presets() -> Vec<MirrorSourcePreset> {
        let mut presets = Vec::new();

        let github_sample =
            "https://github.com/unbound-ui/unbound-ui/releases/download/v1.0.0/app.zip";
        let github_preset_meta: [(&str, &str, &str); 7] = [
            (
                "preset-github-hk",
                "GitHub Releases · HK Direct (gh-proxy.org)",
                "Hong Kong direct route for GitHub Releases and Raw via PrefixWrap.",
            ),
            (
                "preset-github-v4",
                "GitHub Releases · IPv4 Direct (gh-proxy.org)",
                "IPv4 preferred direct route for GitHub Releases and Raw via PrefixWrap.",
            ),
            (
                "preset-github-v6",
                "GitHub Releases · IPv6 Direct (gh-proxy.org)",
                "IPv6 preferred direct route for GitHub Releases and Raw via PrefixWrap.",
            ),
            (
                "preset-github-edgeone",
                "GitHub Releases · EdgeOne (gh-proxy.org)",
                "EdgeOne CDN route for GitHub Releases and Archives via PrefixWrap.",
            ),
            (
                "preset-github-cdn",
                "GitHub Releases · Fastly CDN (gh-proxy.org)",
                "Fastly global CDN route for GitHub Releases and Raw via PrefixWrap.",
            ),
            (
                "preset-github-cloudflare",
                "GitHub Releases · Cloudflare (gh-proxy.org)",
                "Cloudflare fallback route for GitHub Releases and Raw via PrefixWrap.",
            ),
            (
                "preset-github-ghfast",
                "GitHub Releases · ghfast.top",
                "Lowest-priority independent third-party GitHub mirror via PrefixWrap.",
            ),
        ];

        for (builtin_rule, (preset_id, label, description)) in Self::builtin_github_mirrors()
            .into_iter()
            .zip(github_preset_meta)
        {
            let mut rule = builtin_rule;
            rule.id = String::from(preset_id);
            rule.builtin = false;
            presets.push(MirrorSourcePreset {
                preset_id,
                category: MirrorPresetCategory::GitHubReleases,
                label,
                description,
                sample_origin_url: github_sample,
                is_skeleton: false,
                rule,
            });
        }

        presets.push(MirrorSourcePreset {
            preset_id: "preset-github-raw-template",
            category: MirrorPresetCategory::GitHubRaw,
            label: "GitHub Raw · Path Template (gh-proxy.org)",
            description: "PathTemplate mirror for raw.githubusercontent.com using {url} placeholder.",
            sample_origin_url: DEFAULT_GITHUB_PROBE_ORIGIN_URL,
            is_skeleton: false,
            rule: Self {
                id: String::from("preset-github-raw-template"),
                name: String::from("GitHub Raw (PathTemplate)"),
                enabled: true,
                mode: MirrorRuleMode::PathTemplate,
                match_patterns: vec![String::from("raw.githubusercontent.com")],
                target: String::from("https://hk.gh-proxy.org/{url}"),
                priority: 60,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });

        presets.push(MirrorSourcePreset {
            preset_id: "preset-huggingface-hf-mirror",
            category: MirrorPresetCategory::HuggingFace,
            label: "HuggingFace · hf-mirror.com",
            description: "HostReplace mirror for HuggingFace Hub models and datasets.",
            sample_origin_url: "https://huggingface.co/bert-base-uncased/resolve/main/config.json",
            is_skeleton: false,
            rule: Self {
                id: String::from("preset-huggingface-hf-mirror"),
                name: String::from("HuggingFace Mirror (hf-mirror.com)"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![
                    String::from("huggingface.co"),
                    String::from("*.huggingface.co"),
                ],
                target: String::from("https://hf-mirror.com"),
                priority: 70,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });

        presets.push(MirrorSourcePreset {
            preset_id: "preset-pypi-tuna",
            category: MirrorPresetCategory::PyPi,
            label: "PyPI · Tsinghua TUNA",
            description: "HostReplace mirror for PyPI package index via Tsinghua TUNA.",
            sample_origin_url: "https://pypi.org/simple/requests/",
            is_skeleton: false,
            rule: Self {
                id: String::from("preset-pypi-tuna"),
                name: String::from("PyPI Mirror (Tsinghua TUNA)"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![
                    String::from("pypi.org"),
                    String::from("files.pythonhosted.org"),
                ],
                target: String::from("https://pypi.tuna.tsinghua.edu.cn"),
                priority: 80,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });

        presets.push(MirrorSourcePreset {
            preset_id: "preset-crates-rsproxy",
            category: MirrorPresetCategory::CratesIo,
            label: "Crates.io · rsproxy.cn",
            description: "PathTemplate mirror for crates.io crate downloads via rsproxy.cn.",
            sample_origin_url: "https://crates.io/api/v1/crates/serde/1.0.210/download",
            is_skeleton: false,
            rule: Self {
                id: String::from("preset-crates-rsproxy"),
                name: String::from("Crates.io Mirror (rsproxy.cn)"),
                enabled: true,
                mode: MirrorRuleMode::PathTemplate,
                match_patterns: vec![String::from("crates.io"), String::from("static.crates.io")],
                target: String::from("https://rsproxy.cn{path}?{query}"),
                priority: 90,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });

        presets.push(MirrorSourcePreset {
            preset_id: "preset-custom-prefix-skeleton",
            category: MirrorPresetCategory::Custom,
            label: "Custom PrefixWrap Rule",
            description: "Blank PrefixWrap skeleton; fill in your mirror prefix before enabling.",
            sample_origin_url: github_sample,
            is_skeleton: true,
            rule: Self {
                id: String::from("custom-prefix-mirror"),
                name: String::from("Custom Prefix Mirror"),
                enabled: false,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from("github.com")],
                target: String::new(),
                priority: 100,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });
        presets.push(MirrorSourcePreset {
            preset_id: "preset-custom-host-skeleton",
            category: MirrorPresetCategory::Custom,
            label: "Custom HostReplace Rule",
            description: "Blank HostReplace skeleton; fill in your mirror host before enabling.",
            sample_origin_url: "https://assets.example.org/releases/v1.0.0/app.zip",
            is_skeleton: true,
            rule: Self {
                id: String::from("custom-host-mirror"),
                name: String::from("Custom Host Replace Mirror"),
                enabled: false,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("assets.example.org")],
                target: String::new(),
                priority: 110,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });
        presets.push(MirrorSourcePreset {
            preset_id: "preset-custom-template-skeleton",
            category: MirrorPresetCategory::Custom,
            label: "Custom PathTemplate Rule",
            description: "Blank PathTemplate skeleton supporting {url}, {scheme}, {host}, {path}, {query}, and {url_no_scheme}.",
            sample_origin_url: github_sample,
            is_skeleton: true,
            rule: Self {
                id: String::from("custom-template-mirror"),
                name: String::from("Custom Path Template Mirror"),
                enabled: false,
                mode: MirrorRuleMode::PathTemplate,
                match_patterns: vec![String::from("github.com")],
                target: String::new(),
                priority: 120,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
        });

        presets
    }

    #[must_use]
    pub fn preset_by_id(preset_id: &str) -> Option<MirrorSourcePreset> {
        Self::multi_source_presets()
            .into_iter()
            .find(|preset| preset.preset_id == preset_id)
    }

    pub fn validate(&self) -> Result<(), MirrorRuleValidationError> {
        let has_valid_pattern = self.match_patterns.iter().any(|p| !p.trim().is_empty());
        if !has_valid_pattern {
            return Err(MirrorRuleValidationError::new(
                MirrorRuleValidationField::MatchPatterns,
                MirrorRuleValidationCode::EmptyMatchPatterns,
                "At least one source host or URL prefix pattern is required.",
            ));
        }
        validate_mirror_target(self.mode, &self.target, self.is_builtin_github_mirror())
    }

    pub fn validate_for_save(&self) -> Result<(), MirrorRuleValidationError> {
        if !self.enabled && self.target.trim().is_empty() {
            return Ok(());
        }
        self.validate()
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && self.validate().is_ok()
    }

    #[must_use]
    pub fn matches_url(&self, origin: &Url) -> bool {
        if self.is_builtin_github_mirror() && !origin.scheme().eq_ignore_ascii_case("https") {
            return false;
        }

        let raw_url = origin.as_str();
        let host = origin.host_str().unwrap_or_default().to_ascii_lowercase();

        for raw_pattern in &self.match_patterns {
            let pattern = raw_pattern.trim();
            if pattern.is_empty() {
                continue;
            }
            if pattern.contains("://") {
                if raw_url
                    .to_ascii_lowercase()
                    .starts_with(&pattern.to_ascii_lowercase())
                {
                    return true;
                }
            } else if let Some(suffix) = pattern.strip_prefix("*.") {
                let lower_suffix = suffix.to_ascii_lowercase();
                if host == lower_suffix || host.ends_with(&format!(".{lower_suffix}")) {
                    return true;
                }
            } else if host == pattern.to_ascii_lowercase() {
                return true;
            }
        }
        false
    }

    #[must_use]
    pub fn rewrite_url(&self, origin: &Url) -> Option<Url> {
        let target_raw = self.target.trim();
        if target_raw.is_empty() {
            return None;
        }

        let require_https = self.is_builtin_github_mirror();
        if require_https && !origin.scheme().eq_ignore_ascii_case("https") {
            return None;
        }

        let rewritten = match self.mode {
            MirrorRuleMode::PrefixWrap => {
                let target_url = Url::parse(target_raw).ok()?;
                if require_https {
                    if !target_url.scheme().eq_ignore_ascii_case("https") {
                        return None;
                    }
                } else if !matches!(target_url.scheme(), "http" | "https") {
                    return None;
                }
                let prefix = if target_raw.ends_with('/') {
                    target_raw.to_string()
                } else {
                    format!("{target_raw}/")
                };
                if origin
                    .as_str()
                    .to_ascii_lowercase()
                    .starts_with(&prefix.to_ascii_lowercase())
                {
                    return None;
                }
                Url::parse(&format!("{prefix}{}", origin.as_str())).ok()?
            }
            MirrorRuleMode::HostReplace => {
                let target_url = Url::parse(target_raw).ok()?;
                if require_https {
                    if !target_url.scheme().eq_ignore_ascii_case("https") {
                        return None;
                    }
                } else if !matches!(target_url.scheme(), "http" | "https") {
                    return None;
                }
                let mut next = target_url.clone();
                let base_path = target_url.path().trim_end_matches('/');
                let origin_path = origin.path();
                let merged_path = if base_path.is_empty() {
                    origin_path.to_string()
                } else if origin_path.starts_with('/') {
                    format!("{base_path}{origin_path}")
                } else {
                    format!("{base_path}/{origin_path}")
                };
                next.set_path(&merged_path);
                next.set_query(origin.query());
                next.set_fragment(origin.fragment());
                next
            }
            MirrorRuleMode::PathTemplate => {
                let expanded = expand_path_template(target_raw, origin).ok()?;
                if require_https && !expanded.scheme().eq_ignore_ascii_case("https") {
                    return None;
                }
                expanded
            }
        };

        if rewritten.as_str() == origin.as_str() {
            None
        } else {
            Some(rewritten)
        }
    }

    #[must_use]
    pub fn preview_rewrite(&self, sample_url: &str) -> Option<String> {
        self.preview_rewrite_checked(sample_url).ok()
    }

    pub fn preview_rewrite_checked(
        &self,
        sample_url: &str,
    ) -> Result<String, MirrorRuleValidationError> {
        validate_mirror_target(self.mode, &self.target, self.is_builtin_github_mirror())?;

        let sample_trimmed = sample_url.trim();
        let origin = Url::parse(sample_trimmed).map_err(|_| {
            MirrorRuleValidationError::new(
                MirrorRuleValidationField::Target,
                MirrorRuleValidationCode::InvalidSampleUrl,
                "Sample URL for rewrite preview is not a valid URL.",
            )
        })?;
        if !matches!(origin.scheme(), "http" | "https") {
            return Err(MirrorRuleValidationError::with_detail(
                MirrorRuleValidationField::Target,
                MirrorRuleValidationCode::InvalidSampleUrl,
                "Sample URL for rewrite preview must use http:// or https://.",
                origin.scheme(),
            ));
        }

        let rewritten = self.rewrite_url(&origin).ok_or_else(|| {
            MirrorRuleValidationError::new(
                MirrorRuleValidationField::Target,
                MirrorRuleValidationCode::NoRewriteEffect,
                "Mirror rule produces the same URL as the origin or cannot rewrite this sample URL.",
            )
        })?;
        Ok(rewritten.into())
    }

    #[must_use]
    pub fn default_probe_origin_url(&self) -> Option<Url> {
        let github_probe = || {
            if self.is_builtin_github_mirror()
                && let Ok(raw_probe) = Url::parse(DEFAULT_GITHUB_PROBE_ORIGIN_URL)
                && !self.matches_url(&raw_probe)
            {
                return Url::parse(DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL).ok();
            }
            Url::parse(DEFAULT_GITHUB_PROBE_ORIGIN_URL).ok()
        };

        for raw in &self.match_patterns {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains("://") {
                if let Ok(url) = Url::parse(trimmed)
                    && let Some(host) = url.host_str()
                {
                    if is_github_probe_host(host) && (url.path().is_empty() || url.path() == "/") {
                        return github_probe();
                    }
                    return Some(url);
                }
            } else {
                let host = trimmed.trim_start_matches("*.");
                if !host.is_empty() {
                    if is_github_probe_host(host) {
                        return github_probe();
                    }
                    if let Ok(url) = Url::parse(&format!("https://{host}/")) {
                        return Some(url);
                    }
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewrittenCandidate {
    pub rule_id: String,
    pub rule_name: String,
    pub rewritten_url: Url,
    pub bypass_proxy: bool,
    pub fallback_to_origin: bool,
    pub is_builtin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorLatencyBand {
    Fast,
    Moderate,
    SlowOrFailed,
}

impl MirrorLatencyBand {
    #[must_use]
    pub const fn from_latency(latency_ms: Option<u64>) -> Self {
        match latency_ms {
            Some(ms) if ms < 300 => Self::Fast,
            Some(ms) if ms < 1000 => Self::Moderate,
            _ => Self::SlowOrFailed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorProbeResult {
    pub rule_id: String,
    pub probed_url: String,
    pub reachable: bool,
    pub latency_ms: Option<u64>,
    pub status_code: Option<u16>,
    pub method_used: &'static str,
    pub band: MirrorLatencyBand,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MirrorHealthTier {
    Healthy = 0,
    Demoted = 1,
    CircuitOpen = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MirrorHealthRecord {
    pub consecutive_failures: u32,
    pub total_failures: u32,
    pub last_failure_at: Option<Instant>,
    pub cooldown_until: Option<Instant>,
    pub last_success_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct MirrorHealthTracker {
    records: HashMap<String, MirrorHealthRecord>,
    failure_threshold: u32,
    cooldown_duration: Duration,
}

impl Default for MirrorHealthTracker {
    fn default() -> Self {
        Self::new(
            DEFAULT_MIRROR_FAILURE_THRESHOLD,
            Duration::from_secs(DEFAULT_MIRROR_COOLDOWN_SECS),
        )
    }
}

impl MirrorHealthTracker {
    #[must_use]
    pub fn new(failure_threshold: u32, cooldown_duration: Duration) -> Self {
        Self {
            records: HashMap::new(),
            failure_threshold: failure_threshold.max(1),
            cooldown_duration,
        }
    }

    #[must_use]
    pub const fn failure_threshold(&self) -> u32 {
        self.failure_threshold
    }

    #[must_use]
    pub const fn cooldown_duration(&self) -> Duration {
        self.cooldown_duration
    }

    pub fn record_success(&mut self, rule_id: &str) {
        self.record_success_at(rule_id, Instant::now());
    }

    pub fn record_success_at(&mut self, rule_id: &str, now: Instant) {
        let entry = self.records.entry(rule_id.to_string()).or_default();
        entry.consecutive_failures = 0;
        entry.cooldown_until = None;
        entry.last_success_at = Some(now);
    }

    pub fn record_failure(&mut self, rule_id: &str) {
        self.record_failure_at(rule_id, Instant::now());
    }

    pub fn record_failure_at(&mut self, rule_id: &str, now: Instant) {
        let entry = self.records.entry(rule_id.to_string()).or_default();
        if entry.cooldown_until.is_some_and(|until| now >= until) {
            entry.consecutive_failures = 0;
            entry.cooldown_until = None;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.total_failures = entry.total_failures.saturating_add(1);
        entry.last_failure_at = Some(now);
        if entry.consecutive_failures >= self.failure_threshold {
            entry.cooldown_until = Some(now.checked_add(self.cooldown_duration).unwrap_or(now));
        }
    }

    #[must_use]
    pub fn health_tier(&self, rule_id: &str) -> MirrorHealthTier {
        self.health_tier_at(rule_id, Instant::now())
    }

    #[must_use]
    pub fn health_tier_at(&self, rule_id: &str, now: Instant) -> MirrorHealthTier {
        let Some(rec) = self.records.get(rule_id) else {
            return MirrorHealthTier::Healthy;
        };
        if let Some(until) = rec.cooldown_until {
            if now < until {
                return MirrorHealthTier::CircuitOpen;
            }
            return MirrorHealthTier::Healthy;
        }
        if rec.consecutive_failures > 0 {
            MirrorHealthTier::Demoted
        } else {
            MirrorHealthTier::Healthy
        }
    }

    #[must_use]
    pub fn is_circuit_open(&self, rule_id: &str) -> bool {
        self.is_circuit_open_at(rule_id, Instant::now())
    }

    #[must_use]
    pub fn is_circuit_open_at(&self, rule_id: &str, now: Instant) -> bool {
        self.health_tier_at(rule_id, now) == MirrorHealthTier::CircuitOpen
    }

    #[must_use]
    pub fn effective_consecutive_failures_at(&self, rule_id: &str, now: Instant) -> u32 {
        let Some(rec) = self.records.get(rule_id) else {
            return 0;
        };
        if rec.cooldown_until.is_some_and(|until| now >= until) {
            0
        } else {
            rec.consecutive_failures
        }
    }

    #[must_use]
    pub fn record(&self, rule_id: &str) -> Option<&MirrorHealthRecord> {
        self.records.get(rule_id)
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }
}

#[must_use]
pub fn build_rewrite_candidates(
    rules: &[UrlMirrorRule],
    origin: &Url,
    attempted_rule_ids: &HashSet<String>,
) -> Vec<RewrittenCandidate> {
    build_rewrite_candidates_with_health(rules, origin, attempted_rule_ids, None)
}

#[must_use]
pub fn build_rewrite_candidates_with_health(
    rules: &[UrlMirrorRule],
    origin: &Url,
    attempted_rule_ids: &HashSet<String>,
    health: Option<&MirrorHealthTracker>,
) -> Vec<RewrittenCandidate> {
    build_rewrite_candidates_with_health_at(
        rules,
        origin,
        attempted_rule_ids,
        health,
        Instant::now(),
    )
}

#[must_use]
pub fn build_rewrite_candidates_with_health_at(
    rules: &[UrlMirrorRule],
    origin: &Url,
    attempted_rule_ids: &HashSet<String>,
    health: Option<&MirrorHealthTracker>,
    now: Instant,
) -> Vec<RewrittenCandidate> {
    let mut active: Vec<(&UrlMirrorRule, MirrorHealthTier, u32)> = rules
        .iter()
        .filter(|rule| rule.is_active() && !attempted_rule_ids.contains(&rule.id))
        .filter_map(|rule| {
            let (tier, failures) = match health {
                Some(tracker) => (
                    tracker.health_tier_at(&rule.id, now),
                    tracker.effective_consecutive_failures_at(&rule.id, now),
                ),
                None => (MirrorHealthTier::Healthy, 0),
            };
            if tier == MirrorHealthTier::CircuitOpen {
                None
            } else {
                Some((rule, tier, failures))
            }
        })
        .collect();

    active.sort_by(|(a, tier_a, fail_a), (b, tier_b, fail_b)| {
        let lat_a = a.last_latency_ms.unwrap_or(u64::MAX);
        let lat_b = b.last_latency_ms.unwrap_or(u64::MAX);
        tier_a
            .cmp(tier_b)
            .then_with(|| fail_a.cmp(fail_b))
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| lat_a.cmp(&lat_b))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut out = Vec::new();
    for (rule, _, _) in active {
        if !rule.matches_url(origin) {
            continue;
        }
        if let Some(rewritten_url) = rule.rewrite_url(origin) {
            out.push(RewrittenCandidate {
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
                rewritten_url,
                bypass_proxy: rule.bypass_proxy,
                fallback_to_origin: rule.fallback_to_origin,
                is_builtin: rule.is_builtin_github_mirror(),
            });
        }
    }
    out
}

#[must_use]
pub fn mirror_operator_key(url: &Url) -> String {
    let Some(host) = url.host_str() else {
        return String::new();
    };
    let lower = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if lower.is_empty() || lower == "localhost" || lower.parse::<std::net::IpAddr>().is_ok() {
        return lower;
    }
    let labels: Vec<&str> = lower.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() <= 2 {
        return lower;
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    let is_multipart_tld = matches!(
        last_two.as_str(),
        "co.uk"
            | "org.uk"
            | "gov.uk"
            | "ac.uk"
            | "com.cn"
            | "net.cn"
            | "org.cn"
            | "gov.cn"
            | "edu.cn"
            | "ac.cn"
            | "com.hk"
            | "org.hk"
            | "com.tw"
            | "org.tw"
            | "co.jp"
            | "or.jp"
            | "com.au"
            | "net.au"
    );
    if is_multipart_tld && labels.len() >= 3 {
        format!("{}.{last_two}", labels[labels.len() - 3])
    } else {
        last_two
    }
}

#[must_use]
pub fn select_diverse_race_candidates(
    candidates: &[RewrittenCandidate],
    max_mirrors: usize,
) -> Vec<RewrittenCandidate> {
    if max_mirrors == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let mut selected: Vec<RewrittenCandidate> =
        Vec::with_capacity(max_mirrors.min(candidates.len()));
    let mut overflow: Vec<RewrittenCandidate> = Vec::new();
    let mut seen_operators: HashSet<String> = HashSet::new();

    for cand in candidates {
        let key = mirror_operator_key(&cand.rewritten_url);
        if seen_operators.insert(key) {
            if selected.len() < max_mirrors {
                selected.push(cand.clone());
            }
        } else {
            overflow.push(cand.clone());
        }
    }

    for cand in overflow {
        if selected.len() >= max_mirrors {
            break;
        }
        selected.push(cand);
    }

    selected
}

pub fn sort_rules_by_latency(rules: &mut [UrlMirrorRule]) {
    rules.sort_by(|a, b| match (a.last_latency_ms, b.last_latency_ms) {
        (Some(la), Some(lb)) => la.cmp(&lb).then_with(|| a.priority.cmp(&b.priority)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.priority.cmp(&b.priority),
    });
    for (idx, rule) in rules.iter_mut().enumerate() {
        rule.priority = ((idx as i32) + 1) * 10;
    }
}

pub fn supplement_builtin_mirrors(
    rules: &mut Vec<UrlMirrorRule>,
    seeded_ids: &mut BTreeSet<String>,
    builtins: &[UrlMirrorRule],
) -> usize {
    let existing_ids: HashSet<String> = rules.iter().map(|rule| rule.id.clone()).collect();
    let mut added = 0;

    for builtin in builtins {
        if seeded_ids.contains(&builtin.id) {
            continue;
        }
        if !existing_ids.contains(&builtin.id) {
            rules.push(builtin.clone());
            added += 1;
        }
        seeded_ids.insert(builtin.id.clone());
    }

    added
}

#[must_use]
pub fn is_same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_github_mirrors_are_https_only_and_strictly_host_whitelisted() {
        let builtins = UrlMirrorRule::builtin_github_mirrors();
        assert_eq!(builtins.len(), 7);

        let expected_targets = [
            ("https://hk.gh-proxy.org/", BUILTIN_GITHUB_MATCH_HOSTS),
            ("https://v4.gh-proxy.org/", BUILTIN_GITHUB_MATCH_HOSTS),
            ("https://v6.gh-proxy.org/", BUILTIN_GITHUB_MATCH_HOSTS),
            (
                "https://edgeone.gh-proxy.org/",
                BUILTIN_GITHUB_RELEASE_MATCH_HOSTS,
            ),
            ("https://cdn.gh-proxy.org/", BUILTIN_GITHUB_MATCH_HOSTS),
            ("https://gh-proxy.org/", BUILTIN_GITHUB_MATCH_HOSTS),
            ("https://ghfast.top/", BUILTIN_GITHUB_MATCH_HOSTS),
        ];
        for (rule, (expected_target, expected_hosts)) in builtins.iter().zip(expected_targets) {
            assert!(rule.builtin);
            assert!(rule.is_builtin_github_mirror());
            assert!(rule.id.starts_with(BUILTIN_GITHUB_MIRROR_ID_PREFIX));
            assert!(rule.enabled);
            assert!(rule.is_active());
            assert_eq!(rule.mode, MirrorRuleMode::PrefixWrap);
            assert!(rule.bypass_proxy);
            assert!(rule.fallback_to_origin);
            assert_eq!(rule.target, expected_target);
            assert_eq!(
                rule.match_patterns,
                expected_hosts
                    .iter()
                    .map(|h| String::from(*h))
                    .collect::<Vec<_>>()
            );
        }

        let max_priority = builtins.iter().map(|r| r.priority).max().unwrap();
        let ghfast = builtins
            .iter()
            .find(|r| r.id == "builtin-github-ghfast")
            .unwrap();
        assert_eq!(ghfast.priority, max_priority);
        assert!(
            builtins
                .iter()
                .filter(|r| r.id != "builtin-github-ghfast")
                .all(|r| r.priority < ghfast.priority)
        );

        let release_urls = [
            "https://github.com/org/repo/releases/download/v1.0.0/app.zip?sig=1",
            "https://api.github.com/repos/org/repo/releases?per_page=20",
            "https://objects.githubusercontent.com/github-production-release-asset/123?X-Amz-Signature=abc",
            "https://release-assets.githubusercontent.com/assets/456?token=xyz",
        ];
        let attempted = HashSet::new();
        for raw in release_urls {
            let origin = Url::parse(raw).unwrap();
            let candidates = build_rewrite_candidates(&builtins, &origin, &attempted);
            assert_eq!(candidates.len(), 7, "expected 7 candidates for {raw}");
            assert_eq!(
                candidates[0].rewritten_url.as_str(),
                format!("https://hk.gh-proxy.org/{raw}")
            );
            assert_eq!(
                candidates[1].rewritten_url.as_str(),
                format!("https://v4.gh-proxy.org/{raw}")
            );
            assert_eq!(
                candidates[2].rewritten_url.as_str(),
                format!("https://v6.gh-proxy.org/{raw}")
            );
            assert_eq!(candidates.last().unwrap().rule_id, "builtin-github-ghfast");
            assert!(candidates.iter().all(|c| c.is_builtin));
        }

        let raw_url =
            Url::parse("https://raw.githubusercontent.com/org/repo/main/manifest.json").unwrap();
        let raw_candidates = build_rewrite_candidates(&builtins, &raw_url, &attempted);
        assert_eq!(raw_candidates.len(), 6);
        assert!(
            raw_candidates
                .iter()
                .all(|c| c.rule_id != "builtin-github-gh-proxy-edgeone")
        );

        let rejected_urls = [
            "http://github.com/org/repo/releases/download/v1.0.0/app.zip",
            "http://api.github.com/repos/org/repo/releases/latest",
            "https://evil-github.com/org/repo/app.zip",
            "https://github.com.evil.example/org/repo/app.zip",
            "https://example.com/app.zip",
        ];
        for raw in rejected_urls {
            let origin = Url::parse(raw).unwrap();
            let candidates = build_rewrite_candidates(&builtins, &origin, &attempted);
            assert!(
                candidates.is_empty(),
                "builtin mirrors must not match {raw}"
            );
        }

        let mut tampered = builtins[0].clone();
        tampered.target = String::from("http://gh-proxy.com/");
        assert!(!tampered.is_active());
        let origin = Url::parse("https://github.com/org/repo/releases/latest").unwrap();
        assert!(tampered.rewrite_url(&origin).is_none());
    }

    #[test]
    fn skeletons_have_empty_targets_and_are_disabled() {
        let skeletons = UrlMirrorRule::common_source_skeletons();
        assert!(!skeletons.is_empty());
        for rule in skeletons {
            assert!(rule.target.is_empty());
            assert!(!rule.enabled);
            assert!(!rule.is_active());
            assert!(!rule.builtin);
            assert!(rule.bypass_proxy);
            assert!(rule.fallback_to_origin);
        }
    }

    #[test]
    fn prefix_wrap_preserves_full_path_and_signed_query() {
        let rule = UrlMirrorRule {
            id: String::from("r1"),
            name: String::from("Prefix Mirror"),
            enabled: true,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("origin.example.org")],
            target: String::from("https://mirror.example.net"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let origin = Url::parse(
            "https://origin.example.org/org/repo/releases/download/v1.0.0/app.zip?X-Amz-Signature=abc123&expires=999",
        )
        .unwrap();
        assert!(rule.matches_url(&origin));
        let rewritten = rule.rewrite_url(&origin).unwrap();
        assert_eq!(
            rewritten.as_str(),
            "https://mirror.example.net/https://origin.example.org/org/repo/releases/download/v1.0.0/app.zip?X-Amz-Signature=abc123&expires=999"
        );
    }

    #[test]
    fn host_replace_preserves_path_and_query() {
        let rule = UrlMirrorRule {
            id: String::from("r2"),
            name: String::from("Host Replace Mirror"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("*.example.org")],
            target: String::from("https://cdn.example.net/mirror"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let origin =
            Url::parse("https://assets.example.org/v2/file.pjdelta?token=xyz&part=1").unwrap();
        assert!(rule.matches_url(&origin));
        let rewritten = rule.rewrite_url(&origin).unwrap();
        assert_eq!(
            rewritten.as_str(),
            "https://cdn.example.net/mirror/v2/file.pjdelta?token=xyz&part=1"
        );
    }

    #[test]
    fn attempted_rule_set_prevents_rewrite_loops() {
        let rule = UrlMirrorRule {
            id: String::from("loop-rule"),
            name: String::from("Loop Rule"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("a.example"), String::from("b.example")],
            target: String::from("https://b.example"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let origin = Url::parse("https://a.example/item").unwrap();
        let mut attempted = HashSet::new();
        let first = build_rewrite_candidates(std::slice::from_ref(&rule), &origin, &attempted);
        assert_eq!(first.len(), 1);
        attempted.insert(first[0].rule_id.clone());

        let second = build_rewrite_candidates(&[rule], &first[0].rewritten_url, &attempted);
        assert!(second.is_empty());
    }

    #[test]
    fn health_tracker_demotes_failures_opens_circuit_and_recovers_after_cooldown() {
        let rules = vec![
            UrlMirrorRule {
                id: String::from("m-a"),
                name: String::from("Mirror A"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from("github.com")],
                target: String::from("https://mirror-a.example/"),
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: Some(200),
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("m-b"),
                name: String::from("Mirror B"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from("github.com")],
                target: String::from("https://mirror-b.example/"),
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: Some(180),
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("m-c"),
                name: String::from("Mirror C"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from("github.com")],
                target: String::from("https://mirror-c.example/"),
                priority: 20,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: Some(60),
                builtin: false,
            },
        ];

        let origin =
            Url::parse("https://github.com/org/repo/releases/download/v1/app.zip").unwrap();
        let attempted = HashSet::new();
        let t0 = Instant::now();
        let mut tracker = MirrorHealthTracker::new(2, Duration::from_secs(60));

        let initial: Vec<String> = build_rewrite_candidates_with_health_at(
            &rules,
            &origin,
            &attempted,
            Some(&tracker),
            t0,
        )
        .into_iter()
        .map(|c| c.rule_id)
        .collect();
        assert_eq!(initial, vec!["m-a", "m-c", "m-b"]);

        tracker.record_failure_at("m-a", t0);
        assert_eq!(tracker.health_tier_at("m-a", t0), MirrorHealthTier::Demoted);
        let after_one_fail: Vec<String> = build_rewrite_candidates_with_health_at(
            &rules,
            &origin,
            &attempted,
            Some(&tracker),
            t0,
        )
        .into_iter()
        .map(|c| c.rule_id)
        .collect();
        assert_eq!(after_one_fail, vec!["m-c", "m-b", "m-a"]);

        let t1 = t0 + Duration::from_secs(5);
        tracker.record_failure_at("m-a", t1);
        assert!(tracker.is_circuit_open_at("m-a", t1));
        let during_cooldown: Vec<String> = build_rewrite_candidates_with_health_at(
            &rules,
            &origin,
            &attempted,
            Some(&tracker),
            t1,
        )
        .into_iter()
        .map(|c| c.rule_id)
        .collect();
        assert_eq!(during_cooldown, vec!["m-c", "m-b"]);

        let t_recovered = t1 + Duration::from_secs(60);
        assert!(!tracker.is_circuit_open_at("m-a", t_recovered));
        assert_eq!(
            tracker.health_tier_at("m-a", t_recovered),
            MirrorHealthTier::Healthy
        );
        let after_cooldown: Vec<String> = build_rewrite_candidates_with_health_at(
            &rules,
            &origin,
            &attempted,
            Some(&tracker),
            t_recovered,
        )
        .into_iter()
        .map(|c| c.rule_id)
        .collect();
        assert_eq!(after_cooldown, vec!["m-a", "m-c", "m-b"]);

        tracker.record_failure_at("m-c", t_recovered);
        assert_eq!(
            tracker.health_tier_at("m-c", t_recovered),
            MirrorHealthTier::Demoted
        );
        tracker.record_success_at("m-c", t_recovered + Duration::from_secs(1));
        assert_eq!(
            tracker.health_tier_at("m-c", t_recovered + Duration::from_secs(1)),
            MirrorHealthTier::Healthy
        );
    }

    #[test]
    fn sort_rules_by_latency_orders_reachable_first() {
        let mut rules = vec![
            UrlMirrorRule {
                id: String::from("slow"),
                name: String::from("Slow"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.example")],
                target: String::from("https://slow.example"),
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: Some(1200),
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("unprobed"),
                name: String::from("Unprobed"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.example")],
                target: String::from("https://unprobed.example"),
                priority: 5,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            },
            UrlMirrorRule {
                id: String::from("fast"),
                name: String::from("Fast"),
                enabled: true,
                mode: MirrorRuleMode::HostReplace,
                match_patterns: vec![String::from("origin.example")],
                target: String::from("https://fast.example"),
                priority: 30,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: Some(85),
                builtin: false,
            },
        ];

        sort_rules_by_latency(&mut rules);
        assert_eq!(rules[0].id, "fast");
        assert_eq!(rules[0].priority, 10);
        assert_eq!(rules[1].id, "slow");
        assert_eq!(rules[1].priority, 20);
        assert_eq!(rules[2].id, "unprobed");
        assert_eq!(rules[2].priority, 30);
    }

    #[test]
    fn default_probe_origin_url_uses_stable_github_readonly_asset_and_preserves_custom_hosts() {
        let expected_github_probe =
            "https://raw.githubusercontent.com/github/gitignore/main/README.md";

        for rule in UrlMirrorRule::builtin_github_mirrors() {
            let expected = if rule.id == "builtin-github-gh-proxy-edgeone" {
                DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL
            } else {
                expected_github_probe
            };
            assert_eq!(rule.default_probe_origin_url().unwrap().as_str(), expected);
        }

        for pattern in [
            "github.com",
            "raw.githubusercontent.com",
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
            "*.githubusercontent.com",
            "https://github.com/",
        ] {
            let rule = UrlMirrorRule {
                id: String::from("gh-custom"),
                name: String::from("GitHub Custom"),
                enabled: true,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from(pattern)],
                target: String::from("https://mirror.example/"),
                priority: 10,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            };
            assert_eq!(
                rule.default_probe_origin_url().unwrap().as_str(),
                expected_github_probe,
                "pattern `{pattern}` should map to stable GitHub readonly probe"
            );
        }

        let custom_rule = UrlMirrorRule {
            id: String::from("custom-cdn"),
            name: String::from("Custom CDN"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("*.assets.example.org")],
            target: String::from("https://mirror.example.net"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        assert_eq!(
            custom_rule.default_probe_origin_url().unwrap().as_str(),
            "https://assets.example.org/"
        );
    }

    #[test]
    fn region_classification_respects_override_locale_and_timezone_without_network() {
        assert_eq!(
            classify_region_from_signals(Some("cn"), &["en_US.UTF-8"], Some("America/New_York")),
            LocalRegionHint::ChinaMainland
        );
        assert_eq!(
            classify_region_from_signals(Some("global"), &["zh_CN.UTF-8"], Some("Asia/Shanghai")),
            LocalRegionHint::Global
        );
        assert_eq!(
            classify_region_from_signals(None, &["zh_CN.UTF-8"], None),
            LocalRegionHint::ChinaMainland
        );
        assert_eq!(
            classify_region_from_signals(None, &["en_US.UTF-8"], Some("Asia/Shanghai")),
            LocalRegionHint::ChinaMainland
        );
        assert_eq!(
            classify_region_from_signals(None, &["en_US.UTF-8"], Some("America/New_York")),
            LocalRegionHint::Global
        );
        assert_eq!(
            classify_region_from_signals(None, &["zh_TW.UTF-8"], Some("Asia/Taipei")),
            LocalRegionHint::Global
        );
        assert_eq!(
            classify_region_from_signals(None, &["zh_HK.UTF-8"], Some("Asia/Hong_Kong")),
            LocalRegionHint::Global
        );
        assert_eq!(
            classify_region_from_signals(None, &["C.UTF-8"], Some("Asia/Shanghai")),
            LocalRegionHint::ChinaMainland
        );
        assert_eq!(
            classify_region_from_signals(None, &["C.UTF-8"], Some("Asia/Taipei")),
            LocalRegionHint::Global
        );
        assert_eq!(
            classify_region_from_signals(None, &[], None),
            LocalRegionHint::Global
        );
    }

    #[test]
    fn select_diverse_race_candidates_includes_independent_operator() {
        let rules = UrlMirrorRule::builtin_github_mirrors();
        let origin =
            Url::parse("https://github.com/org/repo/releases/download/v1.0.0/app.zip").unwrap();
        let attempted = HashSet::new();
        let all = build_rewrite_candidates(&rules, &origin, &attempted);
        assert_eq!(all.len(), 7);

        let selected = select_diverse_race_candidates(&all, 5);
        assert_eq!(selected.len(), 5);
        let selected_ids: Vec<&str> = selected.iter().map(|c| c.rule_id.as_str()).collect();
        assert!(
            selected_ids.contains(&"builtin-github-ghfast"),
            "independent operator ghfast.top must enter race pool, got {selected_ids:?}"
        );
        assert_eq!(
            selected_ids[0], "builtin-github-gh-proxy-hk",
            "highest priority gh-proxy.org node should remain first"
        );

        assert_eq!(
            mirror_operator_key(&Url::parse("https://hk.gh-proxy.org/foo").unwrap()),
            "gh-proxy.org"
        );
        assert_eq!(
            mirror_operator_key(&Url::parse("https://ghfast.top/foo").unwrap()),
            "ghfast.top"
        );
        assert_eq!(
            mirror_operator_key(&Url::parse("https://cdn.mirror.co.uk/foo").unwrap()),
            "mirror.co.uk"
        );
        assert_eq!(
            mirror_operator_key(&Url::parse("http://127.0.0.1:8080/foo").unwrap()),
            "127.0.0.1"
        );
    }

    #[test]
    fn race_cache_ranks_fast_origin_first_and_expires_after_ttl() {
        let t0 = Instant::now();
        let mut cache = MirrorRaceCache::new(Duration::from_secs(60));

        cache.insert_at(
            "github-release",
            vec![
                MirrorRaceMeasurement {
                    rule_id: Some(String::from("m-fast")),
                    reachable: true,
                    ttfb_ms: Some(120),
                    throughput_bps: 8_000_000,
                    supports_range: true,
                    status_code: Some(206),
                },
                MirrorRaceMeasurement {
                    rule_id: None,
                    reachable: true,
                    ttfb_ms: Some(250),
                    throughput_bps: 4_000_000,
                    supports_range: true,
                    status_code: Some(206),
                },
            ],
            t0,
        );
        let entry = cache.get_at("github-release", t0).unwrap();
        assert!(entry.origin_fast);
        assert_eq!(entry.ranked_ids, vec![None, Some(String::from("m-fast"))]);

        assert!(
            cache
                .get_at("github-release", t0 + Duration::from_secs(61))
                .is_none()
        );

        cache.insert_at(
            "github-release",
            vec![
                MirrorRaceMeasurement {
                    rule_id: None,
                    reachable: true,
                    ttfb_ms: Some(1200),
                    throughput_bps: 150_000,
                    supports_range: true,
                    status_code: Some(206),
                },
                MirrorRaceMeasurement {
                    rule_id: Some(String::from("m-no-range")),
                    reachable: true,
                    ttfb_ms: Some(50),
                    throughput_bps: 9_000_000,
                    supports_range: false,
                    status_code: Some(200),
                },
                MirrorRaceMeasurement {
                    rule_id: Some(String::from("m-hk")),
                    reachable: true,
                    ttfb_ms: Some(90),
                    throughput_bps: 6_000_000,
                    supports_range: true,
                    status_code: Some(206),
                },
                MirrorRaceMeasurement {
                    rule_id: Some(String::from("m-cf")),
                    reachable: true,
                    ttfb_ms: Some(180),
                    throughput_bps: 1_200_000,
                    supports_range: true,
                    status_code: Some(206),
                },
            ],
            t0,
        );
        let entry2 = cache.get_at("github-release", t0).unwrap();
        assert!(!entry2.origin_fast);
        assert_eq!(
            entry2.ranked_ids,
            vec![
                Some(String::from("m-hk")),
                Some(String::from("m-cf")),
                None,
                Some(String::from("m-no-range")),
            ]
        );
    }

    #[test]
    fn path_template_expands_all_standard_placeholders_and_normalizes_slashes_and_query() {
        let origin = Url::parse(
            "https://github.com/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1",
        )
        .unwrap();

        let rule_url = UrlMirrorRule {
            id: String::from("tpl-url"),
            name: String::from("Template URL"),
            enabled: true,
            mode: MirrorRuleMode::PathTemplate,
            match_patterns: vec![String::from("github.com")],
            target: String::from("https://mirror.example/fetch/{url}"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        assert_eq!(
            rule_url.rewrite_url(&origin).unwrap().as_str(),
            "https://mirror.example/fetch/https://github.com/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        let rule_parts = UrlMirrorRule {
            target: String::from("https://cdn.example/{scheme}/{host}/{path}?{query}"),
            ..rule_url.clone()
        };
        assert_eq!(
            rule_parts.rewrite_url(&origin).unwrap().as_str(),
            "https://cdn.example/https/github.com/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        let origin_no_query =
            Url::parse("https://github.com/unbound-ui/unbound-ui/archive/main.zip").unwrap();
        assert_eq!(
            rule_parts.rewrite_url(&origin_no_query).unwrap().as_str(),
            "https://cdn.example/https/github.com/unbound-ui/unbound-ui/archive/main.zip"
        );

        let rule_no_scheme = UrlMirrorRule {
            target: String::from("https://proxy.example/raw/{url_no_scheme}"),
            ..rule_url.clone()
        };
        assert_eq!(
            rule_no_scheme.rewrite_url(&origin).unwrap().as_str(),
            "https://proxy.example/raw/github.com/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        let rule_path_trim = UrlMirrorRule {
            target: String::from("https://mirror.example/v2/{path_trim}"),
            ..rule_url.clone()
        };
        assert_eq!(
            rule_path_trim.rewrite_url(&origin).unwrap().as_str(),
            "https://mirror.example/v2/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        let rule_path_and_query = UrlMirrorRule {
            target: String::from("https://rsproxy.cn/{path_and_query}"),
            ..rule_url
        };
        assert_eq!(
            rule_path_and_query.rewrite_url(&origin).unwrap().as_str(),
            "https://rsproxy.cn/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );
    }

    #[test]
    fn target_and_template_validation_rejects_invalid_inputs_with_structured_errors() {
        let err = validate_mirror_target(MirrorRuleMode::PrefixWrap, "   ", false).unwrap_err();
        assert_eq!(err.field, MirrorRuleValidationField::Target);
        assert_eq!(err.code, MirrorRuleValidationCode::EmptyTarget);

        let err =
            validate_mirror_target(MirrorRuleMode::HostReplace, "ftp://mirror.example", false)
                .unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnsupportedScheme);

        let err = validate_mirror_target(
            MirrorRuleMode::PathTemplate,
            "javascript:alert({url})",
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnsupportedScheme);

        let err =
            validate_mirror_target(MirrorRuleMode::PrefixWrap, "http://mirror.example/", true)
                .unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnsupportedScheme);

        let err =
            validate_path_template("https://mirror.example/{bogus}{path}", false).unwrap_err();
        assert_eq!(
            err.code,
            MirrorRuleValidationCode::UnknownTemplatePlaceholder
        );
        assert_eq!(err.detail.as_deref(), Some("bogus"));

        let err = validate_path_template("https://mirror.example/{}", false).unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::EmptyTemplatePlaceholder);

        let err = validate_path_template("https://mirror.example/{host", false).unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnbalancedTemplateBraces);

        let err = validate_path_template("https://mirror.example/host}", false).unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnbalancedTemplateBraces);

        let err = validate_path_template("https://mirror.example/static/path", false).unwrap_err();
        assert_eq!(
            err.code,
            MirrorRuleValidationCode::MissingTemplatePlaceholder
        );

        let invalid_rule = UrlMirrorRule {
            id: String::from("no-patterns"),
            name: String::from("No Patterns"),
            enabled: true,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("  ")],
            target: String::from("https://mirror.example/"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        let err = invalid_rule.validate().unwrap_err();
        assert_eq!(err.field, MirrorRuleValidationField::MatchPatterns);
        assert_eq!(err.code, MirrorRuleValidationCode::EmptyMatchPatterns);
        assert!(!invalid_rule.is_active());
    }

    #[test]
    fn preview_rewrite_checked_returns_rewritten_url_or_validation_error() {
        let rule = UrlMirrorRule {
            id: String::from("tpl-preview"),
            name: String::from("Template Preview"),
            enabled: true,
            mode: MirrorRuleMode::PathTemplate,
            match_patterns: vec![String::from("crates.io")],
            target: String::from("https://rsproxy.cn{path}?{query}"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        assert_eq!(
            rule.preview_rewrite("https://crates.io/api/v1/crates/serde/1.0.0/download")
                .as_deref(),
            Some("https://rsproxy.cn/api/v1/crates/serde/1.0.0/download")
        );

        let bad_sample = rule.preview_rewrite_checked("not a url").unwrap_err();
        assert_eq!(bad_sample.code, MirrorRuleValidationCode::InvalidSampleUrl);

        let same_origin_rule = UrlMirrorRule {
            target: String::from("https://crates.io{path}?{query}"),
            ..rule
        };
        let no_effect = same_origin_rule
            .preview_rewrite_checked("https://crates.io/api/v1/crates/serde/1.0.0/download")
            .unwrap_err();
        assert_eq!(no_effect.code, MirrorRuleValidationCode::NoRewriteEffect);
    }

    #[test]
    fn multi_source_presets_cover_all_expected_sources_and_instantiate_unique_ids() {
        let presets = UrlMirrorRule::multi_source_presets();
        assert!(presets.len() >= 10);

        for required_category in [
            MirrorPresetCategory::GitHubReleases,
            MirrorPresetCategory::GitHubRaw,
            MirrorPresetCategory::HuggingFace,
            MirrorPresetCategory::PyPi,
            MirrorPresetCategory::CratesIo,
            MirrorPresetCategory::Custom,
        ] {
            assert!(
                presets.iter().any(|p| p.category == required_category),
                "missing preset category {required_category:?}"
            );
        }

        for preset in &presets {
            if !preset.is_skeleton {
                assert!(
                    preset.rule.validate().is_ok(),
                    "preset {} should be valid",
                    preset.preset_id
                );
                assert!(
                    preset
                        .rule
                        .preview_rewrite(preset.sample_origin_url)
                        .is_some(),
                    "preset {} should rewrite its sample URL {}",
                    preset.preset_id,
                    preset.sample_origin_url
                );
            } else {
                assert!(preset.rule.target.is_empty());
                assert!(!preset.rule.enabled);
            }
        }

        let hf = UrlMirrorRule::preset_by_id("preset-huggingface-hf-mirror").unwrap();
        let mut existing = HashSet::new();
        let r1 = hf.instantiate_rule(&existing, 10);
        existing.insert(r1.id.clone());
        let r2 = hf.instantiate_rule(&existing, 20);
        assert_ne!(r1.id, r2.id);
        assert_eq!(r2.priority, 20);
    }

    #[test]
    fn mirror_rule_mode_serde_supports_all_three_modes_and_legacy_default() {
        let toml_text = r#"
id = "r-tpl"
name = "Template Rule"
mode = "path_template"
match_patterns = ["github.com"]
target = "https://mirror.example/{url}"
"#;
        let parsed: UrlMirrorRule = toml::from_str(toml_text).unwrap();
        assert_eq!(parsed.mode, MirrorRuleMode::PathTemplate);
        assert!(parsed.enabled);
        assert!(parsed.is_active());

        let legacy_toml = r#"
id = "r-legacy"
name = "Legacy Rule"
match_patterns = ["github.com"]
target = "https://mirror.example/"
"#;
        let legacy: UrlMirrorRule = toml::from_str(legacy_toml).unwrap();
        assert_eq!(legacy.mode, MirrorRuleMode::PrefixWrap);
    }

    #[test]
    fn supplement_builtin_mirrors_is_idempotent_and_preserves_user_edits() {
        let builtins = UrlMirrorRule::builtin_github_mirrors();
        let old_seeded_ids: BTreeSet<String> = [
            "builtin-github-gh-proxy-hk",
            "builtin-github-gh-proxy-edgeone",
            "builtin-github-gh-proxy-cdn",
            "builtin-github-gh-proxy",
            "builtin-github-ghfast",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let mut rules: Vec<UrlMirrorRule> = builtins
            .iter()
            .filter(|r| old_seeded_ids.contains(&r.id) && r.id != "builtin-github-gh-proxy-hk")
            .cloned()
            .collect();
        if let Some(cdn) = rules
            .iter_mut()
            .find(|r| r.id == "builtin-github-gh-proxy-cdn")
        {
            cdn.enabled = false;
        }
        if let Some(ghfast) = rules.iter_mut().find(|r| r.id == "builtin-github-ghfast") {
            ghfast.priority = 7;
            ghfast.name = String::from("User Tuned ghfast");
        }

        let mut seeded_ids = old_seeded_ids;
        let added_first = supplement_builtin_mirrors(&mut rules, &mut seeded_ids, &builtins);
        assert_eq!(added_first, 2);

        assert!(rules.iter().any(|r| r.id == "builtin-github-gh-proxy-v4"));
        assert!(rules.iter().any(|r| r.id == "builtin-github-gh-proxy-v6"));
        assert!(!rules.iter().any(|r| r.id == "builtin-github-gh-proxy-hk"));

        let cdn = rules
            .iter()
            .find(|r| r.id == "builtin-github-gh-proxy-cdn")
            .unwrap();
        assert!(!cdn.enabled);
        let ghfast = rules
            .iter()
            .find(|r| r.id == "builtin-github-ghfast")
            .unwrap();
        assert_eq!(ghfast.priority, 7);
        assert_eq!(ghfast.name, "User Tuned ghfast");

        let snapshot = rules.clone();
        let added_second = supplement_builtin_mirrors(&mut rules, &mut seeded_ids, &builtins);
        assert_eq!(added_second, 0);
        assert_eq!(rules, snapshot);
        assert_eq!(seeded_ids.len(), builtins.len());
    }

    #[test]
    fn multi_source_presets_include_v4_v6_and_rank_ghfast_lowest() {
        let presets = UrlMirrorRule::multi_source_presets();
        let v4 = presets
            .iter()
            .find(|p| p.preset_id == "preset-github-v4")
            .expect("preset-github-v4 must exist");
        let v6 = presets
            .iter()
            .find(|p| p.preset_id == "preset-github-v6")
            .expect("preset-github-v6 must exist");
        let ghfast = presets
            .iter()
            .find(|p| p.preset_id == "preset-github-ghfast")
            .expect("preset-github-ghfast must exist");

        assert_eq!(v4.rule.target, "https://v4.gh-proxy.org/");
        assert_eq!(v6.rule.target, "https://v6.gh-proxy.org/");
        assert_eq!(ghfast.rule.target, "https://ghfast.top/");
        assert!(v4.rule.priority < ghfast.rule.priority);
        assert!(v6.rule.priority < ghfast.rule.priority);
        for p in presets
            .iter()
            .filter(|p| p.category == MirrorPresetCategory::GitHubReleases)
        {
            assert!(
                p.rule.priority <= ghfast.rule.priority,
                "ghfast must have the lowest GitHub preset priority, got {} for {}",
                p.rule.priority,
                p.preset_id
            );
        }
    }
}
