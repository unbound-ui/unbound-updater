//! 语义化版本解析、比较与发布通道策略。
//!
//! 支持可选前导 `v`、`+build` 构建元数据忽略以及遵循 SemVer 2.0 规范的预发布标识符比较，
//! 并通过 [`VersionPolicy`] 控制稳定版（`Stable`）/预览版（`Preview`）通道过滤、
//! 资产真实存在校验、降级与强制重装行为。

use std::cmp::Ordering;
use std::fmt;

use crate::error::{UpdateError, UpdateResult};
use crate::source::ReleaseMetadata;

/// 允许解析的完整版本字符串最大字节长度（含可选前导 `v` 与 `+build` 元数据）。
pub const MAX_VERSION_LEN: usize = 256;

/// 允许解析的预发布后缀最大字节长度（`-` 之后、`+` 之前），防止异常超长预发布号滥用内存。
pub const MAX_PRERELEASE_LEN: usize = 128;

/// 允许解析的预发布标识符最大段数（按 `.` 分隔），防止恶意超多段输入放大比较开销。
pub const MAX_PRERELEASE_IDENTIFIERS: usize = 32;

/// 语义化版本号（支持可选前导 `v`、预发布后缀与构建元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    /// 主版本号。
    pub major: u64,
    /// 次版本号。
    pub minor: u64,
    /// 修订号。
    pub patch: u64,
    /// 可选预发布标识（如 `rc.1`、`beta.2`）。
    pub pre: Option<String>,
}

impl SemVer {
    /// 解析 `v0.2.0`、`0.2.0`、`0.2.0-rc.1` 或 `1.2.3-beta.1+build.5` 格式的语义化版本号。
    pub fn parse(raw: &str) -> UpdateResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_VERSION_LEN {
            return Err(invalid_version_error(raw));
        }
        let without_prefix = trimmed.strip_prefix('v').unwrap_or(trimmed);
        // 按 SemVer 2.0 规范忽略 `+` 之后的构建元数据
        let without_build = match without_prefix.split_once('+') {
            Some((before, build)) if !build.is_empty() => before,
            Some(_) => return Err(invalid_version_error(raw)),
            None => without_prefix,
        };
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => {
                validate_prerelease(p).map_err(|()| invalid_version_error(raw))?;
                (c, Some(p.to_string()))
            }
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major_str = parts.next().ok_or_else(|| invalid_version_error(raw))?;
        let minor_str = parts.next().ok_or_else(|| invalid_version_error(raw))?;
        let patch_str = parts.next().ok_or_else(|| invalid_version_error(raw))?;
        if parts.next().is_some() {
            return Err(invalid_version_error(raw));
        }

        let major = major_str
            .parse::<u64>()
            .map_err(|_| invalid_version_error(raw))?;
        let minor = minor_str
            .parse::<u64>()
            .map_err(|_| invalid_version_error(raw))?;
        let patch = patch_str
            .parse::<u64>()
            .map_err(|_| invalid_version_error(raw))?;

        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// 判断当前版本是否为预发布版本。
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }

    /// 格式化为不带前导 `v` 的标准版本串。
    #[must_use]
    pub fn to_version_string(&self) -> String {
        match &self.pre {
            Some(pre) => format!("{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => format!("{}.{}.{}", self.major, self.minor, self.patch),
        }
    }

    /// 格式化为带前导 `v` 的标准 Git Tag。
    #[must_use]
    pub fn to_tag(&self) -> String {
        format!("v{}", self.to_version_string())
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pre {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                // 同主次修订号下，正式版优先级高于预发布版
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_prerelease(a, b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 校验预发布后缀非空、字节长度及分段数量均处于安全上限内。
fn validate_prerelease(pre: &str) -> Result<(), ()> {
    if pre.is_empty() || pre.len() > MAX_PRERELEASE_LEN {
        return Err(());
    }
    let mut count = 0usize;
    for id in pre.split('.') {
        if id.is_empty() {
            return Err(());
        }
        count += 1;
        if count > MAX_PRERELEASE_IDENTIFIERS {
            return Err(());
        }
    }
    Ok(())
}

/// 构造非法版本错误，并对异常超长输入按 UTF-8 字符边界截断，避免错误消息放大内存分配。
fn invalid_version_error(raw: &str) -> UpdateError {
    if raw.len() <= MAX_VERSION_LEN {
        return UpdateError::InvalidVersion(raw.to_string());
    }
    let mut end = MAX_VERSION_LEN;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    UpdateError::InvalidVersion(format!("{}...", &raw[..end]))
}

/// 判断预发布标识符是否由纯 ASCII 数字组成（不含 `+`/`-` 等符号）。
#[inline]
fn is_ascii_numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

/// 零分配按十进制数值大小比较任意长度纯 ASCII 数字串，彻底避免 `u64` 溢出退化。
#[inline]
fn compare_numeric_str(left: &str, right: &str) -> Ordering {
    let left_trimmed = left.trim_start_matches('0');
    let right_trimmed = right.trim_start_matches('0');
    left_trimmed
        .len()
        .cmp(&right_trimmed.len())
        .then_with(|| left_trimmed.cmp(right_trimmed))
}

/// 按 SemVer 2.0 第 11 条零分配逐段比较预发布标识符。
fn compare_prerelease(left: &str, right: &str) -> Ordering {
    if left == right {
        return Ordering::Equal;
    }
    let mut left_ids = left.split('.');
    let mut right_ids = right.split('.');
    loop {
        match (left_ids.next(), right_ids.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) => {
                if a == b {
                    continue;
                }
                let ord = match (is_ascii_numeric(a), is_ascii_numeric(b)) {
                    (true, true) => compare_numeric_str(a, b),
                    // 纯数字标识符的优先级低于含字母或连字符的标识符
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => a.cmp(b),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// 规范化版本字符串或 Git Tag，返回 `(带 v 前缀的 Tag, SemVer)`。
pub fn normalize_tag(raw: &str) -> UpdateResult<(String, SemVer)> {
    let ver = SemVer::parse(raw)?;
    Ok((ver.to_tag(), ver))
}

/// 更新发布通道（Stable / Preview 双通道模型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleaseChannel {
    /// 稳定版通道：仅接受非草稿的正式版本（`!draft && !prerelease && !version.is_prerelease()`）。
    #[default]
    Stable,
    /// 预览版通道：接受非草稿的预发布版本与正式版本（按 SemVer 取最高者）。
    Preview,
}

impl ReleaseChannel {
    /// 向后兼容别名：等同于 [`ReleaseChannel::Preview`]。
    #[expect(
        non_upper_case_globals,
        reason = "preserve legacy ReleaseChannel::Prerelease alias for downstream callers"
    )]
    pub const Prerelease: Self = Self::Preview;
}

/// 版本选择与升级判定策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionPolicy {
    /// 目标发布通道。
    pub channel: ReleaseChannel,
    /// 是否允许降级到低于当前版本的目标版本。
    pub allow_downgrade: bool,
    /// 是否允许强制重装与当前相同的版本。
    pub allow_reinstall: bool,
}

impl Default for VersionPolicy {
    fn default() -> Self {
        Self::stable()
    }
}

impl VersionPolicy {
    /// 构造默认稳定版通道策略（仅升级到更高的正式版本）。
    #[must_use]
    pub const fn stable() -> Self {
        Self {
            channel: ReleaseChannel::Stable,
            allow_downgrade: false,
            allow_reinstall: false,
        }
    }

    /// 构造预览版通道策略（允许升级到更高的正式版或预发布版）。
    #[must_use]
    pub const fn preview() -> Self {
        Self {
            channel: ReleaseChannel::Preview,
            allow_downgrade: false,
            allow_reinstall: false,
        }
    }

    /// 构造预发布通道策略（[`VersionPolicy::preview`] 的向后兼容别名）。
    #[must_use]
    pub const fn prerelease() -> Self {
        Self::preview()
    }

    /// 配置是否允许降级安装。
    #[must_use]
    pub const fn with_allow_downgrade(mut self, allow: bool) -> Self {
        self.allow_downgrade = allow;
        self
    }

    /// 配置是否允许同版本强制重装。
    #[must_use]
    pub const fn with_allow_reinstall(mut self, allow: bool) -> Self {
        self.allow_reinstall = allow;
        self
    }

    /// 快捷开启强制模式（同时允许降级与同版本重装）。
    #[must_use]
    pub const fn with_force(mut self, force: bool) -> Self {
        self.allow_downgrade = force;
        self.allow_reinstall = force;
        self
    }

    /// 判断候选版本是否符合当前通道过滤条件。
    #[must_use]
    pub fn accepts_version(&self, candidate: &SemVer) -> bool {
        match self.channel {
            ReleaseChannel::Stable => !candidate.is_prerelease(),
            ReleaseChannel::Preview => true,
        }
    }

    /// 判断发布元数据是否符合当前通道过滤条件（始终拒绝草稿发布）。
    #[must_use]
    pub fn accepts_release(&self, release: &ReleaseMetadata) -> bool {
        if release.draft {
            return false;
        }
        match self.channel {
            ReleaseChannel::Stable => !release.prerelease && !release.version.is_prerelease(),
            ReleaseChannel::Preview => true,
        }
    }

    /// 根据当前版本与候选版本判断是否应当执行更新。
    #[must_use]
    pub fn should_update(&self, current: &SemVer, candidate: &SemVer) -> bool {
        match candidate.cmp(current) {
            Ordering::Greater => true,
            Ordering::Equal => self.allow_reinstall,
            Ordering::Less => self.allow_downgrade,
        }
    }

    /// 从候选发布列表中按通道过滤并选出版本号最高的发布记录。
    #[must_use]
    pub fn select_latest<'a>(
        &self,
        candidates: &'a [ReleaseMetadata],
    ) -> Option<&'a ReleaseMetadata> {
        candidates
            .iter()
            .filter(|release| self.accepts_release(release))
            .max_by(|a, b| a.version.cmp(&b.version))
    }

    /// 从候选发布列表中按通道过滤并校验全部 `required_assets` 均真实存在后，选出版本号最高的发布记录。
    ///
    /// 若最高版本缺少当前平台所需资产（例如仍在 CI 编译中），会自动跳过该版本继续检查更早版本；
    /// 若所有候选均不满足条件，返回 `None`。
    #[must_use]
    pub fn select_latest_with_assets<'a>(
        &self,
        candidates: &'a [ReleaseMetadata],
        required_assets: &[&str],
    ) -> Option<&'a ReleaseMetadata> {
        candidates
            .iter()
            .filter(|release| {
                self.accepts_release(release) && release.has_all_assets(required_assets)
            })
            .max_by(|a, b| a.version.cmp(&b.version))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_enforces_prerelease_length_and_identifier_limits() {
        // 恰好达到预发布字节长度上限应允许通过
        let max_pre = "a".repeat(MAX_PRERELEASE_LEN);
        let ok_ver = format!("1.2.3-{max_pre}");
        assert!(SemVer::parse(&ok_ver).is_ok());

        // 超出预发布字节长度上限应拒绝
        let too_long_pre = "a".repeat(MAX_PRERELEASE_LEN + 1);
        let err_ver = format!("1.2.3-{too_long_pre}");
        assert!(matches!(
            SemVer::parse(&err_ver),
            Err(UpdateError::InvalidVersion(_))
        ));

        // 恰好达到预发布段数上限应允许通过
        let max_segments = std::iter::repeat_n("1", MAX_PRERELEASE_IDENTIFIERS)
            .collect::<Vec<_>>()
            .join(".");
        assert!(SemVer::parse(&format!("1.2.3-{max_segments}")).is_ok());

        // 超出预发布段数上限应拒绝
        let too_many_segments = std::iter::repeat_n("1", MAX_PRERELEASE_IDENTIFIERS + 1)
            .collect::<Vec<_>>()
            .join(".");
        assert!(matches!(
            SemVer::parse(&format!("1.2.3-{too_many_segments}")),
            Err(UpdateError::InvalidVersion(_))
        ));
    }

    #[test]
    fn parse_enforces_total_version_len_and_truncates_oversized_error() {
        let prefix = "1.0.0+";
        let max_build = "b".repeat(MAX_VERSION_LEN - prefix.len());
        assert!(SemVer::parse(&format!("{prefix}{max_build}")).is_ok());

        let oversized = format!("1.0.0-{}", "x".repeat(4096));
        let err = SemVer::parse(&oversized).expect_err("oversized version must fail");
        match err {
            UpdateError::InvalidVersion(msg) => {
                assert!(msg.ends_with("..."));
                assert!(msg.len() <= MAX_VERSION_LEN + 3);
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn compare_prerelease_handles_arbitrary_length_numbers_without_u64_overflow() {
        let small = SemVer::parse("1.0.0-2").expect("parse 2");
        let huge_26 = SemVer::parse("1.0.0-99999999999999999999999999").expect("parse 26 digits");
        let huge_27 = SemVer::parse("1.0.0-100000000000000000000000000").expect("parse 27 digits");
        let alpha = SemVer::parse("1.0.0-alpha").expect("parse alpha");
        let hyphen_one = SemVer::parse("1.0.0--1").expect("parse -1");
        let plus_one = SemVer {
            major: 1,
            minor: 0,
            patch: 0,
            pre: Some(String::from("+1")),
        };

        // 超越 u64::MAX 的纯数字段依然按十进制数值比较，且优先级低于非纯数字段
        assert!(small < huge_26);
        assert!(huge_26 < huge_27);
        assert!(huge_27 < alpha);
        // 带连字符或 `+` 号的标识符并非纯数字，优先级高于纯数字标识符
        assert!(small < hyphen_one);
        assert!(small < plus_one);
    }

    #[test]
    fn compare_prerelease_follows_semver_2_precedence_chain() {
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        let parsed: Vec<SemVer> = ordered
            .iter()
            .map(|raw| SemVer::parse(raw).expect("valid semver"))
            .collect();
        for pair in parsed.windows(2) {
            assert!(pair[0] < pair[1], "expected {} < {}", pair[0], pair[1]);
        }
        assert_eq!(parsed[0].to_string(), parsed[0].to_version_string());
        assert_eq!(parsed[7].to_string(), parsed[7].to_version_string());
    }
}
