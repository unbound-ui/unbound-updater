//! URL 镜像重写规则（[`UrlMirrorRule`]）、受控内置 GitHub 镜像预设与会话降权防环路路由引擎。
//!
//! 安全与行为约束：
//! - [`UrlMirrorRule::builtin_github_mirrors`] 提供 7 条受控内置公开 HTTPS GitHub 镜像预设，
//!   严格限定主机白名单与 HTTPS-only，且仅对显式声明 `allow_mirror = true` 的公开只读请求生效；
//! - 发生镜像重写或跨域重定向时强制剥离敏感认证头，下载制品终态强制执行 SHA-256 校验；
//! - [`UrlMirrorRule::common_source_skeletons`] 仍保留空白骨架，供用户按需配置其他自定义镜像源；
//! - `PrefixWrap`、`HostReplace` 与 `PathTemplate` 三模式均支持完整保留原始 `path` 与 `query`（含临时签名参数），
//!   并提供结构化目标/模板合法性校验与多源常见镜像预设库；
//! - 每次请求维护已尝试规则 ID 集合，防止 302 重定向链引发重写环路，并结合 [`MirrorHealthTracker`]
//!   实现会话内失败降权与临时熔断自动回退。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;

/// 内置 GitHub 公开镜像规则 ID 统一前缀。
pub const BUILTIN_GITHUB_MIRROR_ID_PREFIX: &str = "builtin-github-";

/// 内置 GitHub 公开镜像严格允许匹配的主机白名单（全量：含 Releases、API 与 Raw）。
pub const BUILTIN_GITHUB_MATCH_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "raw.githubusercontent.com",
];

/// 内置 GitHub Release/Archive 专用镜像白名单（不含 `raw.githubusercontent.com`，用于如腾讯云 EdgeOne 等不反代 raw 域名的节点）。
pub const BUILTIN_GITHUB_RELEASE_MATCH_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// GitHub 镜像规则默认只读回退探针 URL（避免探测被反代拦截的裸根路径 `https://github.com/`）。
pub const DEFAULT_GITHUB_PROBE_ORIGIN_URL: &str =
    "https://raw.githubusercontent.com/github/gitignore/main/README.md";

/// 仅匹配 Release/Archive 主机（不匹配 `raw.githubusercontent.com`）的 GitHub 镜像默认只读探针 URL。
pub const DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL: &str =
    "https://github.com/octocat/Hello-World/archive/refs/heads/master.zip";

/// 环境变量：显式覆写本地零隐私区域启发结果（`"cn"` / `"global"`）。
pub const ENV_REGION_HINT: &str = "UNBOUND_UI_REGION_HINT";

/// 按需并发竞速测速结果缓存默认有效期（6 小时，单位：秒）。
pub const DEFAULT_MIRROR_RACE_TTL_SECS: u64 = 6 * 3600;

/// 竞速阶段判定直连原站“足够快”的默认首字节延迟阈值（毫秒）。
pub const DEFAULT_ORIGIN_FAST_THRESHOLD_MS: u64 = 400;

/// 镜像路由策略模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRoutingMode {
    /// 自动模式（默认）：结合本地代理状态、零隐私区域启发与按需并发竞速动态决策直连或镜像优先。
    #[default]
    Auto,
    /// 始终仅直连原站，不应用镜像重写。
    DirectOnly,
    /// 始终优先尝试已启用的镜像，失败后再回退原站。
    MirrorFirst,
}

/// 零隐私本地网络区域启发结论（仅依据本地环境变量、系统 Locale 与时区名推导，绝不发起外网 IP 定位请求）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalRegionHint {
    /// 中国大陆网络环境（无活动代理时自动启用镜像加速池优先，直连原站参与竞速与兜底）。
    ChinaMainland,
    /// 全球/非大陆网络环境（默认直连原站优先，仅当直连失败时回退镜像）。
    Global,
}

/// 纯函数：根据显式覆写、Locale 列表与时区字符串推导本地网络区域启发（便于离线确定性单测）。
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
        // 剥离 `.utf8` / `@euro` 等编码后缀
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

/// 零隐私检测本机所处网络区域启发（仅读取本地环境变量、Locale 与系统时区名，不发起任何网络请求）。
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

/// 单条候选在按需并发竞速中的实测指标（`rule_id == None` 代表直连原站）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRaceMeasurement {
    /// 候选镜像规则 ID（`None` 表示直连原站）。
    pub rule_id: Option<String>,
    /// 竞速探针是否可达。
    pub reachable: bool,
    /// 首字节响应延迟（毫秒）。
    pub ttfb_ms: Option<u64>,
    /// 实测吞吐速率（字节/秒）。
    pub throughput_bps: u64,
    /// 是否支持 HTTP 206 `Range` 分片。
    pub supports_range: bool,
    /// HTTP 状态码（若有）。
    pub status_code: Option<u16>,
}

/// 单一主机桶的按需竞速缓存条目。
#[derive(Debug, Clone)]
pub struct MirrorRaceCacheEntry {
    /// 竞速胜出排序（`None` 表示直连原站，`Some(id)` 表示镜像规则 ID）。
    pub ranked_ids: Vec<Option<String>>,
    /// 竞速中直连原站是否足够快（`< DEFAULT_ORIGIN_FAST_THRESHOLD_MS` 且可达）。
    pub origin_fast: bool,
    /// 测速完成时刻。
    pub measured_at: Instant,
    /// 各候选完整实测明细。
    pub outcomes: Vec<MirrorRaceMeasurement>,
}

/// 进程内按需并发竞速缓存（默认 TTL 6 小时，仅内存存活，零后台轮询）。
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
    /// 构造指定 TTL 的按需竞速缓存。
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
        }
    }

    /// 获取缓存 TTL。
    #[must_use]
    pub const fn ttl(&self) -> Duration {
        self.ttl
    }

    /// 查询当前未过期的竞速缓存条目。
    #[must_use]
    pub fn get(&self, bucket: &str) -> Option<&MirrorRaceCacheEntry> {
        self.get_at(bucket, Instant::now())
    }

    /// 在指定时刻查询未过期的竞速缓存条目（便于确定性单测）。
    #[must_use]
    pub fn get_at(&self, bucket: &str, now: Instant) -> Option<&MirrorRaceCacheEntry> {
        let entry = self.entries.get(bucket)?;
        if now.saturating_duration_since(entry.measured_at) < self.ttl {
            Some(entry)
        } else {
            None
        }
    }

    /// 写入某主机桶的竞速测速结果并计算排序。
    pub fn insert(&mut self, bucket: impl Into<String>, outcomes: Vec<MirrorRaceMeasurement>) {
        self.insert_at(bucket, outcomes, Instant::now());
    }

    /// 在指定时刻写入某主机桶的竞速测速结果并计算排序。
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

    /// 清空全部竞速缓存。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// 根据按需并发竞速实测指标对可达候选排序，返回 `(排序后 ID 列表, 直连原站是否足够快)`。
///
/// 排序原则：
/// 1. 若直连原站可达且首字节延迟 `< DEFAULT_ORIGIN_FAST_THRESHOLD_MS`（400ms），直连原站排第一；
/// 2. 支持 HTTP 206 `Range` 的候选优先于不支持的候选；
/// 3. 按实测吞吐速率降序，再按首字节延迟升序与规则 ID 升序稳定排序。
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

/// 会话内触发临时熔断的默认连续失败阈值。
pub const DEFAULT_MIRROR_FAILURE_THRESHOLD: u32 = 2;

/// 会话内临时熔断默认冷却时长（秒）。
pub const DEFAULT_MIRROR_COOLDOWN_SECS: u64 = 300;

/// `PathTemplate` 模式支持的全部标准 URL 占位符名称（不含花括号）。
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

/// 镜像 URL 重写模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRuleMode {
    /// 前缀包裹模式：将镜像前缀直接拼接在完整原始 URL 之前。
    ///
    /// 示例：`target = "https://mirror.example/"` + `https://origin.example/a/b?sig=1`
    /// → `https://mirror.example/https://origin.example/a/b?sig=1`。
    #[default]
    PrefixWrap,
    /// 域名替换模式：仅替换原始 URL 的 scheme/host/port（及可选前缀路径），
    /// 完整保留原始 `path` 与 `query`。
    ///
    /// 示例：`target = "https://mirror.example"` + `https://origin.example/a/b?sig=1`
    /// → `https://mirror.example/a/b?sig=1`。
    HostReplace,
    /// 自定义路径/URL 模板模式：按模板展开标准 URL 占位符变量。
    ///
    /// 支持 `{url}`、`{url_no_scheme}`、`{scheme}`、`{host}`、`{path}`、`{path_trim}`、
    /// `{query}`、`{path_and_query}`。
    ///
    /// 示例：`target = "https://mirror.example/proxy/{host}{path}?{query}"` +
    /// `https://origin.example/a/b?sig=1` →
    /// `https://mirror.example/proxy/origin.example/a/b?sig=1`。
    PathTemplate,
}

impl MirrorRuleMode {
    /// 返回与序列化格式一致的稳定模式标识字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrefixWrap => "prefix_wrap",
            Self::HostReplace => "host_replace",
            Self::PathTemplate => "path_template",
        }
    }
}

/// 镜像规则校验失败对应的字段归属（供设置界面精准高亮对应输入行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRuleValidationField {
    /// 规则名称。
    Name,
    /// 匹配源域名/前缀列表。
    MatchPatterns,
    /// 目标地址或路径模板。
    Target,
    /// 重写模式。
    Mode,
}

/// 镜像规则校验失败的结构化错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorRuleValidationCode {
    /// 目标地址或模板为空。
    EmptyTarget,
    /// 未配置任何有效匹配域名或 URL 前缀。
    EmptyMatchPatterns,
    /// 目标地址不是合法 URL。
    InvalidTargetUrl,
    /// 目标地址协议不受支持（仅允许 `http` / `https`，内置规则仅允许 `https`）。
    UnsupportedScheme,
    /// 目标 URL 缺少有效主机名。
    MissingHost,
    /// 路径模板中存在未闭合或孤立的 `{` / `}` 花括号。
    UnbalancedTemplateBraces,
    /// 路径模板中存在空占位符 `{}`。
    EmptyTemplatePlaceholder,
    /// 路径模板中包含未定义的占位符变量。
    UnknownTemplatePlaceholder,
    /// `PathTemplate` 模式模板未包含任何标准占位符。
    MissingTemplatePlaceholder,
    /// 路径模板展开后无法组成合法的 `http(s)` URL。
    InvalidExpandedTemplateUrl,
    /// 重写后的 URL 与原始 URL 完全一致（无实际重写效果）。
    NoRewriteEffect,
    /// 预览输入的示例 URL 非法。
    InvalidSampleUrl,
}

/// 面向 UI 与保存前拦截的结构化镜像规则校验错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorRuleValidationError {
    /// 出错字段。
    pub field: MirrorRuleValidationField,
    /// 稳定错误码。
    pub code: MirrorRuleValidationCode,
    /// 面向用户的清晰英文诊断文案。
    pub message: String,
    /// 可选补充明细（例如未知占位符名或非法协议名）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl MirrorRuleValidationError {
    /// 构造无补充明细的校验错误。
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

    /// 构造附带补充明细的校验错误。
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

/// 多源镜像预设分类（供设置界面分组展示与筛选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorPresetCategory {
    /// GitHub Releases 与多线路加速镜像。
    GitHubReleases,
    /// GitHub Raw 静态文件镜像。
    GitHubRaw,
    /// HuggingFace 模型与数据集镜像。
    HuggingFace,
    /// PyPI Python 包源镜像。
    PyPi,
    /// Crates.io Rust 包源镜像。
    CratesIo,
    /// 自定义规则骨架。
    Custom,
}

/// 可供设置界面一键添加的多源镜像预设定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSourcePreset {
    /// 预设稳定唯一标识符。
    pub preset_id: &'static str,
    /// 所属源分类。
    pub category: MirrorPresetCategory,
    /// 面向 UI 菜单/卡片的预设名称。
    pub label: &'static str,
    /// 预设适用场景与模式说明。
    pub description: &'static str,
    /// 推荐用于实时重写预览的示例原始 URL。
    pub sample_origin_url: &'static str,
    /// 是否为需要用户自填目标地址的空白骨架。
    pub is_skeleton: bool,
    /// 预设对应的规则模板。
    pub rule: UrlMirrorRule,
}

impl MirrorSourcePreset {
    /// 基于现有规则 ID 集合实例化一条不冲突的新规则，并设置指定优先级。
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

/// 路径模板解析后的片段。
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

/// 使用标准 URL 占位符将 `PathTemplate` 展开为目标 [`Url`]。
///
/// 展开行为：
/// - `{url}`：完整原始 URL；
/// - `{url_no_scheme}`：去除 `scheme://` 后的完整剩余部分；
/// - `{scheme}`：原始协议（如 `https`）；
/// - `{host}`：原始主机名（若含显式端口则保留 `host:port`）；
/// - `{path}`：原始路径（自动归一化紧邻 `/{path}` 产生的双斜杠）；
/// - `{path_trim}`：去除前导 `/` 的原始路径；
/// - `{query}`：原始查询参数（不含 `?`；若模板中为 `?{query}` 且原始查询为空，自动清理孤立 `?`）；
/// - `{path_and_query}`：原始路径与可选 `?query`；
/// - 若模板未显式消费查询参数且原始 URL 带有 `query`，则自动保留原始 `query`（防止丢失签名参数）。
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

/// 校验 `PathTemplate` 模板字符串语法、占位符集合、协议与示例展开结果。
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

/// 校验指定重写模式下的目标地址或路径模板合法性。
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

/// 单条 URL 镜像重写规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlMirrorRule {
    /// 规则唯一标识符（用于 302 链防环路追踪与排序持久化）。
    pub id: String,
    /// 用户可读规则名称。
    pub name: String,
    /// 是否启用该规则。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 重写模式（`PrefixWrap`、`HostReplace` 或 `PathTemplate`）。
    #[serde(default)]
    pub mode: MirrorRuleMode,
    /// 源域名或 URL 前缀匹配列表（支持精确主机、`*.domain` 通配或完整 `https://...` 前缀）。
    #[serde(default)]
    pub match_patterns: Vec<String>,
    /// 镜像目标前缀、目标域名或路径模板。
    #[serde(default)]
    pub target: String,
    /// 优先级（数值越小越优先）。
    #[serde(default)]
    pub priority: i32,
    /// 命中该镜像时是否绕过系统/手动代理（默认 `true`）。
    #[serde(default = "default_true")]
    pub bypass_proxy: bool,
    /// 镜像失败或校验失败时是否允许回退至下一规则或原站（默认 `true`）。
    #[serde(default = "default_true")]
    pub fallback_to_origin: bool,
    /// 最近一次手动探针测速延迟（毫秒；未测速或失败时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_latency_ms: Option<u64>,
    /// 是否为框架内置公开镜像预设（默认 `false`）。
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
    /// 生成内置的分级公开 HTTPS GitHub 镜像预设池（7 条多运营商/多 CDN 节点）。
    ///
    /// 分级顺序：
    /// 1. `hk.gh-proxy.org`（三网直连香港节点，priority 10）
    /// 2. `v4.gh-proxy.org`（IPv4 优选直连节点，priority 12）
    /// 3. `v6.gh-proxy.org`（IPv6 优选直连节点，priority 15）
    /// 4. `edgeone.gh-proxy.org`（腾讯云 EdgeOne，仅匹配 Releases/Archive 主机以避开 raw 502，priority 20）
    /// 5. `cdn.gh-proxy.org`（Fastly CDN，亚太/全球加速，priority 30）
    /// 6. `gh-proxy.org`（Cloudflare 兜底节点，priority 50）
    /// 7. `ghfast.top`（独立第三方运营冗余，降权至内置最低优先级，priority 90）
    ///
    /// 所有内置规则均固定为 `PrefixWrap`、`enabled = true`、`bypass_proxy = true`、
    /// `fallback_to_origin = true`、`builtin = true`，并严格限定 HTTPS-only 与主机白名单。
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

    /// 判断当前规则是否为内置 GitHub 镜像预设。
    #[must_use]
    pub fn is_builtin_github_mirror(&self) -> bool {
        self.builtin || self.id.starts_with(BUILTIN_GITHUB_MIRROR_ID_PREFIX)
    }

    /// 生成常见开源托管源空白骨架（不含第三方目标地址）。
    ///
    /// 所有骨架的 `target` 均为 `""` 且 `enabled = false`，由用户按需填入自己的镜像地址或模板后启用。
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

    /// 返回面向设置界面的多源/多版本内置镜像预设库。
    ///
    /// 涵盖 GitHub 多线路镜像、GitHub Raw/Release 路径模板、HuggingFace、PyPI、Crates.io
    /// 以及自定义空白骨架，供 `unbound-settings` 一键构造有效规则。
    #[must_use]
    pub fn multi_source_presets() -> Vec<MirrorSourcePreset> {
        let mut presets = Vec::new();

        // 1. GitHub 多线路公开镜像（PrefixWrap）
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

        // 2. GitHub Raw 路径模板预设（PathTemplate）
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

        // 3. HuggingFace 镜像预设（HostReplace）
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

        // 4. PyPI 镜像预设（HostReplace）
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

        // 5. Crates.io 镜像预设（PathTemplate）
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

        // 6. 自定义多模式空白骨架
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

    /// 按稳定预设 ID 查找多源镜像预设。
    #[must_use]
    pub fn preset_by_id(preset_id: &str) -> Option<MirrorSourcePreset> {
        Self::multi_source_presets()
            .into_iter()
            .find(|preset| preset.preset_id == preset_id)
    }

    /// 严格校验当前规则配置（匹配模式、目标地址/模板语法与协议安全约束）。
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

    /// 保存前校验：允许已禁用且目标留空的草稿骨架，对所有已启用或已填写目标的规则执行严格校验。
    pub fn validate_for_save(&self) -> Result<(), MirrorRuleValidationError> {
        if !self.enabled && self.target.trim().is_empty() {
            return Ok(());
        }
        self.validate()
    }

    /// 规则是否处于可执行状态（已启用且通过模式与目标合法性校验）。
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && self.validate().is_ok()
    }

    /// 判断给定原始 URL 是否匹配当前规则的任意源模式。
    ///
    /// 内置 GitHub 镜像预设额外强制 `origin` 必须使用 `https` 协议。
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

    /// 对原始 URL 执行镜像重写，完整保留原始 `path` 与 `query`。
    ///
    /// 若目标地址为空、目标 URL/模板非法、违反内置 HTTPS-only 约束或与原始 URL 相同，则返回 `None`。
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
                // 若目标不含尾斜杠，自动补齐 `/` 以便拼装 `https://mirror.example/https://...`
                let prefix = if target_raw.ends_with('/') {
                    target_raw.to_string()
                } else {
                    format!("{target_raw}/")
                };
                // 避免对已包裹同一前缀的 URL 重复包裹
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

    /// 对示例 URL 执行纯内存重写预览（仅返回成功改写后的 URL 字符串，不触发网络请求）。
    #[must_use]
    pub fn preview_rewrite(&self, sample_url: &str) -> Option<String> {
        self.preview_rewrite_checked(sample_url).ok()
    }

    /// 对示例 URL 执行带结构化校验错误的重写预览（供设置页直接展示预览结果或错误提示）。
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

    /// 构造默认只读探针 URL（当宿主未提供专属探针地址时，尝试使用首个匹配源）。
    ///
    /// 对匹配 GitHub 主机的规则统一回退至稳定公开只读静态资源
    /// [`DEFAULT_GITHUB_PROBE_ORIGIN_URL`]，避免裸根路径 `https://github.com/` 被反代拦截；
    /// 非 GitHub 自定义规则保持 `https://{host}/`。
    #[must_use]
    pub fn default_probe_origin_url(&self) -> Option<Url> {
        let github_probe = || {
            // 若为内置镜像且显式排除了 raw.githubusercontent.com（如 EdgeOne），改用 github.com 轻量归档探针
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

/// 单条镜像重写候选结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewrittenCandidate {
    /// 命中的镜像规则 ID。
    pub rule_id: String,
    /// 命中的镜像规则名称。
    pub rule_name: String,
    /// 重写后的目标 URL。
    pub rewritten_url: Url,
    /// 是否对该次镜像请求绕过代理。
    pub bypass_proxy: bool,
    /// 失败后是否允许继续回退下一候选或原站。
    pub fallback_to_origin: bool,
    /// 是否为内置 GitHub 镜像规则（用于在 `Auto` 区域感知路由下区分内置镜像与用户自定义镜像）。
    pub is_builtin: bool,
}

/// 镜像探针延迟等级（对应 UI 红/黄/绿徽标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorLatencyBand {
    /// 延迟 `< 300ms`（绿色）。
    Fast,
    /// 延迟 `300..1000ms`（黄色）。
    Moderate,
    /// 延迟 `>= 1000ms` 或探测失败（红色）。
    SlowOrFailed,
}

impl MirrorLatencyBand {
    /// 根据探测延迟毫秒数归类等级。
    #[must_use]
    pub const fn from_latency(latency_ms: Option<u64>) -> Self {
        match latency_ms {
            Some(ms) if ms < 300 => Self::Fast,
            Some(ms) if ms < 1000 => Self::Moderate,
            _ => Self::SlowOrFailed,
        }
    }
}

/// 单条镜像规则的手动只读探针测速结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorProbeResult {
    /// 对应镜像规则 ID。
    pub rule_id: String,
    /// 实际探测的重写后 URL。
    pub probed_url: String,
    /// 是否探测可达。
    pub reachable: bool,
    /// 往返延迟（毫秒）。
    pub latency_ms: Option<u64>,
    /// HTTP 状态码（若有）。
    pub status_code: Option<u16>,
    /// 实际采用的探测方式（`"HEAD"` 或 `"GET(Range)"`）。
    pub method_used: &'static str,
    /// 延迟等级。
    pub band: MirrorLatencyBand,
    /// 失败诊断信息（成功时为 `None`）。
    pub error: Option<String>,
}

/// 镜像规则在当前会话中的健康分级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MirrorHealthTier {
    /// 健康（无近期失败，或熔断冷却期已满并自动恢复参与路由）。
    Healthy = 0,
    /// 已降权（存在未达熔断阈值的近期失败，排在健康镜像之后）。
    Demoted = 1,
    /// 临时熔断中（冷却期内暂时跳过，待冷却期满后自动恢复）。
    CircuitOpen = 2,
}

/// 单条镜像规则的会话内健康度记录。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MirrorHealthRecord {
    /// 当前连续失败次数（成功或冷却期满后重置/失效）。
    pub consecutive_failures: u32,
    /// 会话内累计失败次数。
    pub total_failures: u32,
    /// 最近一次失败时刻。
    pub last_failure_at: Option<Instant>,
    /// 临时熔断冷却截止时刻（若处于熔断期）。
    pub cooldown_until: Option<Instant>,
    /// 最近一次成功时刻。
    pub last_success_at: Option<Instant>,
}

/// 会话内镜像健康度追踪器（支持失败降权与临时熔断冷却自动恢复）。
///
/// 仅在当前进程会话内存活，不持久化到磁盘，也不引入任何后台静默轮询。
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
    /// 构造指定连续失败阈值与临时熔断冷却时长的会话健康度追踪器。
    #[must_use]
    pub fn new(failure_threshold: u32, cooldown_duration: Duration) -> Self {
        Self {
            records: HashMap::new(),
            failure_threshold: failure_threshold.max(1),
            cooldown_duration,
        }
    }

    /// 返回触发临时熔断的连续失败阈值。
    #[must_use]
    pub const fn failure_threshold(&self) -> u32 {
        self.failure_threshold
    }

    /// 返回临时熔断冷却时长。
    #[must_use]
    pub const fn cooldown_duration(&self) -> Duration {
        self.cooldown_duration
    }

    /// 记录指定镜像规则本次请求成功，清除其降权与熔断状态。
    pub fn record_success(&mut self, rule_id: &str) {
        self.record_success_at(rule_id, Instant::now());
    }

    /// 在指定时刻记录镜像规则成功（便于离线确定性单测注入时钟）。
    pub fn record_success_at(&mut self, rule_id: &str, now: Instant) {
        let entry = self.records.entry(rule_id.to_string()).or_default();
        entry.consecutive_failures = 0;
        entry.cooldown_until = None;
        entry.last_success_at = Some(now);
    }

    /// 记录指定镜像规则本次请求失败；达到阈值时触发临时熔断。
    pub fn record_failure(&mut self, rule_id: &str) {
        self.record_failure_at(rule_id, Instant::now());
    }

    /// 在指定时刻记录镜像规则失败（便于离线确定性单测注入时钟）。
    pub fn record_failure_at(&mut self, rule_id: &str, now: Instant) {
        let entry = self.records.entry(rule_id.to_string()).or_default();
        // 若此前处于熔断且冷却期已过，重新从 1 次失败起计，避免一次试探失败立即永久锁死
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

    /// 查询指定镜像规则在当前时刻的健康分级。
    #[must_use]
    pub fn health_tier(&self, rule_id: &str) -> MirrorHealthTier {
        self.health_tier_at(rule_id, Instant::now())
    }

    /// 查询指定镜像规则在给定时刻的健康分级。
    #[must_use]
    pub fn health_tier_at(&self, rule_id: &str, now: Instant) -> MirrorHealthTier {
        let Some(rec) = self.records.get(rule_id) else {
            return MirrorHealthTier::Healthy;
        };
        if let Some(until) = rec.cooldown_until {
            if now < until {
                return MirrorHealthTier::CircuitOpen;
            }
            // 冷却期已过，自动恢复为健康态参与路由
            return MirrorHealthTier::Healthy;
        }
        if rec.consecutive_failures > 0 {
            MirrorHealthTier::Demoted
        } else {
            MirrorHealthTier::Healthy
        }
    }

    /// 查询指定镜像规则当前是否处于临时熔断冷却期。
    #[must_use]
    pub fn is_circuit_open(&self, rule_id: &str) -> bool {
        self.is_circuit_open_at(rule_id, Instant::now())
    }

    /// 查询指定镜像规则在给定时刻是否处于临时熔断冷却期。
    #[must_use]
    pub fn is_circuit_open_at(&self, rule_id: &str, now: Instant) -> bool {
        self.health_tier_at(rule_id, now) == MirrorHealthTier::CircuitOpen
    }

    /// 查询指定镜像规则在给定时刻的有效连续失败次数（冷却期已过视为 0）。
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

    /// 读取指定镜像规则的健康记录快照（若存在）。
    #[must_use]
    pub fn record(&self, rule_id: &str) -> Option<&MirrorHealthRecord> {
        self.records.get(rule_id)
    }

    /// 清空全部会话健康记录。
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

/// 无状态 URL 镜像重写候选生成器。
///
/// 按 `priority` 与已有测速延迟升序筛选匹配且未在 `attempted_rule_ids` 中出现过的启用规则，
/// 保证初始请求与 302 重定向链均不会重复命中同一规则造成环路。
#[must_use]
pub fn build_rewrite_candidates(
    rules: &[UrlMirrorRule],
    origin: &Url,
    attempted_rule_ids: &HashSet<String>,
) -> Vec<RewrittenCandidate> {
    build_rewrite_candidates_with_health(rules, origin, attempted_rule_ids, None)
}

/// 结合会话内健康度追踪器的 URL 镜像重写候选生成器。
///
/// 排序规则（确定性）：
/// 1. 处于临时熔断冷却期（[`MirrorHealthTier::CircuitOpen`]）的镜像暂时跳过；
/// 2. 健康镜像（[`MirrorHealthTier::Healthy`]）优先于降权镜像（[`MirrorHealthTier::Demoted`]）；
/// 3. 同健康分级内按有效连续失败次数、规则 `priority`、已有 `last_latency_ms`（有延迟优于未测速）
///    及规则 `id` 升序排列。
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

/// 在指定时刻构建结合会话健康度的 URL 镜像重写候选列表（便于离线确定性单测）。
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

/// 从镜像目标 URL 提取运营方/根域名分组键，用于竞速选池去重分层。
///
/// 例如 `https://hk.gh-proxy.org/...` 与 `https://cdn.gh-proxy.org/...` 均归为 `"gh-proxy.org"`，
/// 而 `https://ghfast.top/...` 归为 `"ghfast.top"`。
/// 常见多段国家级后缀（如 `.com.cn` / `.co.uk` / `.com.hk`）保留三级标签。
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

/// 按运营方/根域名分层去重挑选竞速候选池。
///
/// 第一轮优先为每个不同的运营方保留最高优先级候选（保证独立运营方如 `ghfast.top` 必进竞速池，
/// 不被单一运营方的子域名挤出）；第二轮按原优先级顺序用剩余候选补齐至 `max_mirrors`。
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

/// 按探针测速延迟升序重排镜像规则，并重算连续优先级（10, 20, 30...）。
///
/// 可达规则排在前列并按延迟升序排列；未测速或不可达规则保留相对顺序排在后列。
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

/// 按已播种 builtin ID 集合幂等增补新增的内置镜像规则。
///
/// - 仅追加从未出现在 `seeded_ids` 中、且当前 `rules` 里也不存在同 ID 的内置规则；
/// - 已在 `seeded_ids` 中的规则（即使用户已删除、禁用、编辑或改排）绝不复活或覆写；
/// - 追加后将所有未曾记录的内置 ID 写入 `seeded_ids`，保证重复调用严格幂等；
/// - 返回本次新追加的规则数量。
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

/// 判断两个 URL 是否同源（scheme、host、有效端口完全一致）。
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

        // ghfast.top 必须为内置规则最低优先级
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

        // Release/Archive 与 GitHub Releases API 主机应命中全部 7 条内置镜像，
        // raw.githubusercontent.com 应排除 EdgeOne（命中 6 条）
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

        // 非白名单域名与非 HTTPS 原始链接严禁命中内置镜像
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

        // 若内置规则目标被篡改为非 HTTPS，应自动失活且拒绝重写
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

        // 初始全部健康：按 priority 升序，同 priority 按 last_latency_ms 升序 -> m-a, m-c, m-b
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

        // m-a 失败 1 次（未达熔断阈值 2）：降权排到健康镜像之后 -> m-c, m-b, m-a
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

        // m-a 连续失败 2 次：触发临时熔断，冷却期内跳过 -> m-c, m-b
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

        // 冷却期满后（t1 + 60s）：自动恢复参与路由 -> m-a, m-c, m-b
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

        // 降权后一次成功即可立刻恢复健康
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

        // 1. 内置 GitHub 镜像预设按是否匹配 raw 域选择对应只读探针（EdgeOne 避开 raw 502）
        for rule in UrlMirrorRule::builtin_github_mirrors() {
            let expected = if rule.id == "builtin-github-gh-proxy-edgeone" {
                DEFAULT_GITHUB_RELEASE_PROBE_ORIGIN_URL
            } else {
                expected_github_probe
            };
            assert_eq!(rule.default_probe_origin_url().unwrap().as_str(), expected);
        }

        // 2. 任意匹配 GitHub 主机的自定义规则均回退到稳定公开只读静态资源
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

        // 3. 非 GitHub 自定义规则保持 https://{host}/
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
        // 非中文 Locale 不得短路时区信号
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

        // 直连原站 < 400ms 且可达：原站置顶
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

        // 超过 TTL 后自动失效
        assert!(
            cache
                .get_at("github-release", t0 + Duration::from_secs(61))
                .is_none()
        );

        // 直连原站慢（>= 400ms）时，支持 Range 且吞吐更高的镜像排第一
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

        // 1. {url} 占位符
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

        // 2. {scheme} / {host} / {path}（自动去重 /{path} 双斜杠）/ {query}
        let rule_parts = UrlMirrorRule {
            target: String::from("https://cdn.example/{scheme}/{host}/{path}?{query}"),
            ..rule_url.clone()
        };
        assert_eq!(
            rule_parts.rewrite_url(&origin).unwrap().as_str(),
            "https://cdn.example/https/github.com/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        // 无 query 时应清理孤立的 `?`
        let origin_no_query =
            Url::parse("https://github.com/unbound-ui/unbound-ui/archive/main.zip").unwrap();
        assert_eq!(
            rule_parts.rewrite_url(&origin_no_query).unwrap().as_str(),
            "https://cdn.example/https/github.com/unbound-ui/unbound-ui/archive/main.zip"
        );

        // 3. {url_no_scheme}
        let rule_no_scheme = UrlMirrorRule {
            target: String::from("https://proxy.example/raw/{url_no_scheme}"),
            ..rule_url.clone()
        };
        assert_eq!(
            rule_no_scheme.rewrite_url(&origin).unwrap().as_str(),
            "https://proxy.example/raw/github.com/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        // 4. {path_trim} 且未显式消费 {query} 时自动保留签名查询参数
        let rule_path_trim = UrlMirrorRule {
            target: String::from("https://mirror.example/v2/{path_trim}"),
            ..rule_url.clone()
        };
        assert_eq!(
            rule_path_trim.rewrite_url(&origin).unwrap().as_str(),
            "https://mirror.example/v2/unbound-ui/unbound-ui/releases/download/v1.2.3/app.zip?sig=abc&k=1"
        );

        // 5. {path_and_query}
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
        // 空目标
        let err = validate_mirror_target(MirrorRuleMode::PrefixWrap, "   ", false).unwrap_err();
        assert_eq!(err.field, MirrorRuleValidationField::Target);
        assert_eq!(err.code, MirrorRuleValidationCode::EmptyTarget);

        // 非法协议（ftp / javascript）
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

        // 内置规则禁止 http
        let err =
            validate_mirror_target(MirrorRuleMode::PrefixWrap, "http://mirror.example/", true)
                .unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnsupportedScheme);

        // 未知占位符
        let err =
            validate_path_template("https://mirror.example/{bogus}{path}", false).unwrap_err();
        assert_eq!(
            err.code,
            MirrorRuleValidationCode::UnknownTemplatePlaceholder
        );
        assert_eq!(err.detail.as_deref(), Some("bogus"));

        // 空占位符
        let err = validate_path_template("https://mirror.example/{}", false).unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::EmptyTemplatePlaceholder);

        // 未闭合花括号
        let err = validate_path_template("https://mirror.example/{host", false).unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnbalancedTemplateBraces);

        // 孤立右花括号
        let err = validate_path_template("https://mirror.example/host}", false).unwrap_err();
        assert_eq!(err.code, MirrorRuleValidationCode::UnbalancedTemplateBraces);

        // 无占位符
        let err = validate_path_template("https://mirror.example/static/path", false).unwrap_err();
        assert_eq!(
            err.code,
            MirrorRuleValidationCode::MissingTemplatePlaceholder
        );

        // 缺少匹配域名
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

        // 所有非骨架预设都应通过校验并能重写各自示例 URL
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

        // 唯一 ID 分配不与已有集合冲突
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

        // 旧版未显式写 mode 的配置保持默认 PrefixWrap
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
        // 模拟已播种过旧 5 条内置集合的老用户：
        // - 已删除 builtin-github-gh-proxy-hk
        // - 已禁用 builtin-github-gh-proxy-cdn
        // - 已改排并编辑 builtin-github-ghfast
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

        // 仅新增 v4/v6，已删除的 hk 不被复活
        assert!(rules.iter().any(|r| r.id == "builtin-github-gh-proxy-v4"));
        assert!(rules.iter().any(|r| r.id == "builtin-github-gh-proxy-v6"));
        assert!(!rules.iter().any(|r| r.id == "builtin-github-gh-proxy-hk"));

        // 已禁用/改排/编辑的既有规则保持原样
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

        // 重复执行必须严格幂等（无新增、无重复、无优先级漂移）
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
