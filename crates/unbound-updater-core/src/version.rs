use std::cmp::Ordering;
use std::fmt;

use crate::error::{UpdateError, UpdateResult};
use crate::source::ReleaseMetadata;

pub const MAX_VERSION_LEN: usize = 256;

pub const MAX_PRERELEASE_LEN: usize = 128;

pub const MAX_PRERELEASE_IDENTIFIERS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> UpdateResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_VERSION_LEN {
            return Err(invalid_version_error(raw));
        }
        let without_prefix = trimmed.strip_prefix('v').unwrap_or(trimmed);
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

    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }

    #[must_use]
    pub fn to_version_string(&self) -> String {
        match &self.pre {
            Some(pre) => format!("{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => format!("{}.{}.{}", self.major, self.minor, self.patch),
        }
    }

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

#[inline]
fn is_ascii_numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

#[inline]
fn compare_numeric_str(left: &str, right: &str) -> Ordering {
    let left_trimmed = left.trim_start_matches('0');
    let right_trimmed = right.trim_start_matches('0');
    left_trimmed
        .len()
        .cmp(&right_trimmed.len())
        .then_with(|| left_trimmed.cmp(right_trimmed))
}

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

pub fn normalize_tag(raw: &str) -> UpdateResult<(String, SemVer)> {
    let ver = SemVer::parse(raw)?;
    Ok((ver.to_tag(), ver))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleaseChannel {
    #[default]
    Stable,
    Preview,
}

impl ReleaseChannel {
    #[expect(
        non_upper_case_globals,
        reason = "preserve legacy ReleaseChannel::Prerelease alias for downstream callers"
    )]
    pub const Prerelease: Self = Self::Preview;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionPolicy {
    pub channel: ReleaseChannel,
    pub allow_downgrade: bool,
    pub allow_reinstall: bool,
}

impl Default for VersionPolicy {
    fn default() -> Self {
        Self::stable()
    }
}

impl VersionPolicy {
    #[must_use]
    pub const fn stable() -> Self {
        Self {
            channel: ReleaseChannel::Stable,
            allow_downgrade: false,
            allow_reinstall: false,
        }
    }

    #[must_use]
    pub const fn preview() -> Self {
        Self {
            channel: ReleaseChannel::Preview,
            allow_downgrade: false,
            allow_reinstall: false,
        }
    }

    #[must_use]
    pub const fn prerelease() -> Self {
        Self::preview()
    }

    #[must_use]
    pub const fn with_allow_downgrade(mut self, allow: bool) -> Self {
        self.allow_downgrade = allow;
        self
    }

    #[must_use]
    pub const fn with_allow_reinstall(mut self, allow: bool) -> Self {
        self.allow_reinstall = allow;
        self
    }

    #[must_use]
    pub const fn with_force(mut self, force: bool) -> Self {
        self.allow_downgrade = force;
        self.allow_reinstall = force;
        self
    }

    #[must_use]
    pub fn accepts_version(&self, candidate: &SemVer) -> bool {
        match self.channel {
            ReleaseChannel::Stable => !candidate.is_prerelease(),
            ReleaseChannel::Preview => true,
        }
    }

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

    #[must_use]
    pub fn should_update(&self, current: &SemVer, candidate: &SemVer) -> bool {
        match candidate.cmp(current) {
            Ordering::Greater => true,
            Ordering::Equal => self.allow_reinstall,
            Ordering::Less => self.allow_downgrade,
        }
    }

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
        let max_pre = "a".repeat(MAX_PRERELEASE_LEN);
        let ok_ver = format!("1.2.3-{max_pre}");
        assert!(SemVer::parse(&ok_ver).is_ok());

        let too_long_pre = "a".repeat(MAX_PRERELEASE_LEN + 1);
        let err_ver = format!("1.2.3-{too_long_pre}");
        assert!(matches!(
            SemVer::parse(&err_ver),
            Err(UpdateError::InvalidVersion(_))
        ));

        let max_segments = std::iter::repeat_n("1", MAX_PRERELEASE_IDENTIFIERS)
            .collect::<Vec<_>>()
            .join(".");
        assert!(SemVer::parse(&format!("1.2.3-{max_segments}")).is_ok());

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

        assert!(small < huge_26);
        assert!(huge_26 < huge_27);
        assert!(huge_27 < alpha);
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
