//! 跨应用共享网络档案（[`SharedNetworkProfile`]）、两层继承、v2 一次性迁移播种与惰性热重载存储。
//!
//! - 默认 OS 标准路径：
//!   - Windows：`%APPDATA%/<namespace>/network.toml`
//!   - Linux / macOS：`$XDG_CONFIG_HOME/<namespace>/network.toml` 或 `~/.config/<namespace>/network.toml`
//!   - 默认 `namespace = "unbound-ui"`，支持环境变量 `UNBOUND_UI_NETWORK_PROFILE`（直接路径覆写）
//!     与 `UNBOUND_UI_NETWORK_NAMESPACE`（命名空间覆写）；
//! - Schema v2 一次性内置镜像播种：首次创建默认档案或从 v1 迁移至 v2 时仅注入一次内置公开
//!   HTTPS GitHub 镜像预设并将 `builtin_mirrors_seeded` 置为 `true`，此后完全尊重用户编辑、
//!   排序、禁用或删除操作，同时提供 [`SharedNetworkProfile::restore_builtin_github_mirrors`] 显式恢复；
//! - 写盘采用同目录临时文件 + `sync_all` + Unix `0600` 权限 + 原子 `rename`，杜绝多进程并发撕裂；
//! - 基于文件 `mtime` 惰性热重载，不常驻后台文件监听线程；
//! - 支持 TOML / JSON 导入导出，导出时默认剥离代理密码。

use std::collections::{BTreeSet, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::error::{UpdaterError, UpdaterResult};
use crate::network::mirror::{
    MirrorRoutingMode, MirrorRuleValidationError, UrlMirrorRule, supplement_builtin_mirrors,
};
use crate::network::proxy::NetworkProxyConfig;
use crate::network::remote_mirrors::SignedMirrorCatalog;

/// 默认共享网络档案命名空间。
pub const DEFAULT_NETWORK_NAMESPACE: &str = "unbound-ui";
/// 共享网络档案默认文件名。
pub const NETWORK_PROFILE_FILE_NAME: &str = "network.toml";
/// 环境变量：直接覆写共享网络档案完整路径。
pub const ENV_NETWORK_PROFILE_PATH: &str = "UNBOUND_UI_NETWORK_PROFILE";
/// 环境变量：覆写共享网络档案默认命名空间。
pub const ENV_NETWORK_NAMESPACE: &str = "UNBOUND_UI_NETWORK_NAMESPACE";
/// 历史 v1 共享网络档案 Schema 版本号（向后兼容读取并自动迁移）。
pub const NETWORK_PROFILE_SCHEMA_VERSION_V1: u32 = 1;
/// 历史 v2 共享网络档案 Schema 版本号（向后兼容读取并自动迁移）。
pub const NETWORK_PROFILE_SCHEMA_VERSION_V2: u32 = 2;
/// 历史 v3 共享网络档案 Schema 版本号（向后兼容读取并自动迁移至 v4）。
pub const NETWORK_PROFILE_SCHEMA_VERSION_V3: u32 = 3;
/// 当前共享网络档案 Schema 版本号（v4：区域感知路由策略 + 多 CDN 分级内置 GitHub 镜像池）。
pub const NETWORK_PROFILE_SCHEMA_VERSION: u32 = 4;
/// 已退役的旧内置 `ghproxy.net` 镜像规则 ID（v2 → v3 迁移时定向清理未修改条目）。
const RETIRED_GHPROXY_NET_RULE_ID: &str = "builtin-github-ghproxy-net";
/// 已退役的旧内置 `ghproxy.net` 镜像规范化目标地址（不含尾斜杠）。
const RETIRED_GHPROXY_NET_TARGET_NORM: &str = "https://ghproxy.net";
/// 旧内置 Cloudflare 默认镜像规则 ID（v3 → v4 迁移时定向升级未修改的 `gh-proxy.com`）。
const LEGACY_GH_PROXY_RULE_ID: &str = "builtin-github-gh-proxy";
/// 旧内置 Cloudflare 默认镜像规范化目标地址（不含尾斜杠）。
const LEGACY_GH_PROXY_TARGET_NORM: &str = "https://gh-proxy.com";
/// 旧内置 ghfast 镜像规则 ID（v3 → v4 迁移时调整未修改默认优先级至最低位）。
const LEGACY_GHFAST_RULE_ID: &str = "builtin-github-ghfast";
/// 旧内置 ghfast 镜像规范化目标地址（不含尾斜杠）。
const LEGACY_GHFAST_TARGET_NORM: &str = "https://ghfast.top";
/// 扩充 v4/v6 前的旧内置 GitHub 镜像 ID 集合（用于兼容缺少 `seeded_builtin_ids` 的存量档案）。
const LEGACY_V4_BUILTIN_MIRROR_IDS: &[&str] = &[
    "builtin-github-gh-proxy-hk",
    "builtin-github-gh-proxy-edgeone",
    "builtin-github-gh-proxy-cdn",
    "builtin-github-gh-proxy",
    "builtin-github-ghfast",
];

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 手动模式默认下载并发线程数。
pub const DEFAULT_MANUAL_DOWNLOAD_THREADS: u8 = 1;
/// 手动模式最小下载并发线程数。
pub const MIN_MANUAL_DOWNLOAD_THREADS: u8 = 1;
/// 下载并发线程数硬上限（所有模式统一封顶）。
pub const MAX_DOWNLOAD_THREADS: u8 = 16;
/// 自适应模式显式配置非零上限时的最小值。
pub const MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS: u8 = 2;
/// 网络配置文件（TOML/JSON）单次读取、导入与持久化允许的最大字节数（512 KiB）。
pub const MAX_NETWORK_PROFILE_BYTES: usize = 512 * 1024;
/// 单个网络档案允许的最大镜像规则总数。
pub const MAX_MIRROR_RULES: usize = 128;
/// 单条镜像规则允许的最大源匹配模式数量。
pub const MAX_MIRROR_RULE_MATCH_PATTERNS: usize = 32;
/// 代理 `no_proxy` 列表允许的最大条目数。
pub const MAX_NO_PROXY_ENTRIES: usize = 256;
/// `seeded_builtin_ids` 集合允许的最大条目数。
pub const MAX_SEEDED_BUILTIN_IDS: usize = 128;
/// 单条镜像规则 ID 允许的最大字节长度。
pub const MAX_MIRROR_RULE_ID_LEN: usize = 128;
/// 单条镜像规则名称允许的最大字节长度。
pub const MAX_MIRROR_RULE_NAME_LEN: usize = 256;
/// 单条镜像规则目标地址/模板允许的最大字节长度。
pub const MAX_MIRROR_RULE_TARGET_LEN: usize = 2048;
/// 单条镜像规则匹配模式允许的最大字节长度。
pub const MAX_MIRROR_PATTERN_LEN: usize = 512;
/// 单条 `no_proxy` 规则允许的最大字节长度。
pub const MAX_NO_PROXY_ENTRY_LEN: usize = 256;
/// 手动代理主机名允许的最大字节长度（RFC 1035 上限）。
pub const MAX_PROXY_HOST_LEN: usize = 255;
/// 手动代理认证字段（用户名/密码）允许的最大字节长度。
pub const MAX_PROXY_AUTH_FIELD_LEN: usize = 512;

#[derive(Serialize)]
struct RedactedNetworkProfileRef<'a> {
    schema_version: u32,
    proxy: NetworkProxyConfig,
    download: NetworkDownloadConfig,
    mirror_routing_mode: MirrorRoutingMode,
    mirror_rules: &'a [UrlMirrorRule],
    builtin_mirrors_seeded: bool,
    seeded_builtin_ids: &'a BTreeSet<String>,
    remote_mirrors_revision: u64,
}

/// 下载并发控制模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadConcurrencyMode {
    /// 手动固定并发连接数。
    Manual,
    /// 智能自适应并发连接数（默认）。
    #[default]
    Adaptive,
}

/// 经归一化解析后的引擎运行时下载并发策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedDownloadConcurrency {
    /// 固定并发连接数（钳制 `1..=16`）。
    Fixed(u8),
    /// 智能自适应并发策略（硬上限钳制 `2..=16`）。
    Adaptive {
        /// 自适应模式允许的最大并发连接数。
        max_connections: u8,
    },
}

impl Default for ResolvedDownloadConcurrency {
    fn default() -> Self {
        Self::Adaptive {
            max_connections: NetworkDownloadConfig::auto_adaptive_max_threads(),
        }
    }
}

impl ResolvedDownloadConcurrency {
    /// 返回当前策略允许的最大并发连接数（至少为 `1`，硬封顶 `16`）。
    #[must_use]
    pub fn max_connections(self) -> usize {
        match self {
            Self::Fixed(n) => {
                usize::from(n.clamp(MIN_MANUAL_DOWNLOAD_THREADS, MAX_DOWNLOAD_THREADS))
            }
            Self::Adaptive { max_connections } => usize::from(
                max_connections.clamp(MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS, MAX_DOWNLOAD_THREADS),
            ),
        }
    }

    /// 是否启用智能自适应并发模式。
    #[must_use]
    pub const fn is_adaptive(self) -> bool {
        matches!(self, Self::Adaptive { .. })
    }
}

/// 共享下载并发加速配置（持久化于 `SharedNetworkProfile.download`，schema v4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkDownloadConfig {
    /// 并发模式（`manual` 或 `adaptive`，默认 `adaptive`）。
    #[serde(default)]
    pub mode: DownloadConcurrencyMode,
    /// 手动固定并发线程数（默认 `1`，归一化钳制 `1..=16`）。
    #[serde(default = "default_manual_threads")]
    pub manual_threads: u8,
    /// 自适应模式最大线程上限（`0` 表示按设备硬件自动计算 `min(16, max(4, 2 * available_parallelism))`；非零钳制 `2..=16`）。
    #[serde(default)]
    pub adaptive_max_threads: u8,
}

const fn default_manual_threads() -> u8 {
    DEFAULT_MANUAL_DOWNLOAD_THREADS
}

impl Default for NetworkDownloadConfig {
    fn default() -> Self {
        Self {
            mode: DownloadConcurrencyMode::Adaptive,
            manual_threads: DEFAULT_MANUAL_DOWNLOAD_THREADS,
            adaptive_max_threads: 0,
        }
    }
}

impl NetworkDownloadConfig {
    /// 按主机硬件并发度计算默认的自适应最大线程上限：
    /// `min(16, max(4, 2 * available_parallelism))`。
    #[must_use]
    pub fn auto_adaptive_max_threads() -> u8 {
        let cpus = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        let doubled = cpus.saturating_mul(2);
        let clamped = doubled.clamp(4, usize::from(MAX_DOWNLOAD_THREADS));
        clamped as u8
    }

    /// 返回归一化后的配置副本（`manual_threads` 钳制 `1..=16`，`adaptive_max_threads` 保持 `0` 或钳制 `2..=16`）。
    #[must_use]
    pub fn normalize(self) -> Self {
        let manual_threads = self
            .manual_threads
            .clamp(MIN_MANUAL_DOWNLOAD_THREADS, MAX_DOWNLOAD_THREADS);
        let adaptive_max_threads = if self.adaptive_max_threads == 0 {
            0
        } else {
            self.adaptive_max_threads
                .clamp(MIN_ADAPTIVE_MAX_DOWNLOAD_THREADS, MAX_DOWNLOAD_THREADS)
        };
        Self {
            mode: self.mode,
            manual_threads,
            adaptive_max_threads,
        }
    }

    /// 解析为供传输层与更新协调器直接消费的运行时并发策略。
    #[must_use]
    pub fn resolve_concurrency(self) -> ResolvedDownloadConcurrency {
        let normalized = self.normalize();
        match normalized.mode {
            DownloadConcurrencyMode::Manual => {
                ResolvedDownloadConcurrency::Fixed(normalized.manual_threads)
            }
            DownloadConcurrencyMode::Adaptive => {
                let max_connections = if normalized.adaptive_max_threads == 0 {
                    Self::auto_adaptive_max_threads()
                } else {
                    normalized.adaptive_max_threads
                };
                ResolvedDownloadConcurrency::Adaptive { max_connections }
            }
        }
    }
}

/// 网络档案两层继承模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkProfileMode {
    /// 继承跨应用共享网络档案（默认）。
    #[default]
    InheritShared,
    /// 使用当前应用的独立覆盖档案。
    AppOverride,
}

/// 共享或应用独立覆盖的网络配置档案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedNetworkProfile {
    /// 档案格式版本号（当前为 `4`，向后兼容读取 `1`/`2`/`3` 并自动迁移）。
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// 网络代理与超时配置。
    #[serde(default)]
    pub proxy: NetworkProxyConfig,
    /// 下载并发加速配置（必填字段，默认 `Adaptive` + `adaptive_max_threads = 0` 自动定上限）。
    pub download: NetworkDownloadConfig,
    /// 镜像路由策略模式（`auto` / `direct_only` / `mirror_first`，默认 `auto` 区域与代理感知）。
    #[serde(default)]
    pub mirror_routing_mode: MirrorRoutingMode,
    /// URL 镜像重写规则列表（首次创建或 v1 迁移时自动播种内置公开 HTTPS GitHub 镜像）。
    #[serde(default)]
    pub mirror_rules: Vec<UrlMirrorRule>,
    /// 是否已完成内置 GitHub 镜像预设的一次性播种。
    ///
    /// 置为 `true` 后，用户对内置镜像的任何编辑、排序、禁用或删除均会被永久尊重，不再强行复活。
    #[serde(default)]
    pub builtin_mirrors_seeded: bool,
    /// 已播种过的内置 GitHub 镜像 ID 集合（用于后续版本按 ID 幂等增补新内置节点，绝不复活用户已删条目）。
    #[serde(default)]
    pub seeded_builtin_ids: BTreeSet<String>,
    /// 最近一次应用的签名远程镜像目录单调修订号（防回滚；`0` 表示尚未应用过远程目录）。
    #[serde(default)]
    pub remote_mirrors_revision: u64,
}

const fn default_schema_version() -> u32 {
    NETWORK_PROFILE_SCHEMA_VERSION
}

impl Default for SharedNetworkProfile {
    fn default() -> Self {
        let mirror_rules = UrlMirrorRule::builtin_github_mirrors();
        let seeded_builtin_ids: BTreeSet<String> =
            mirror_rules.iter().map(|rule| rule.id.clone()).collect();
        Self {
            schema_version: NETWORK_PROFILE_SCHEMA_VERSION,
            proxy: NetworkProxyConfig::default(),
            download: NetworkDownloadConfig::default(),
            mirror_routing_mode: MirrorRoutingMode::default(),
            mirror_rules,
            builtin_mirrors_seeded: true,
            seeded_builtin_ids,
            remote_mirrors_revision: 0,
        }
    }
}

impl SharedNetworkProfile {
    /// 返回脱敏副本（导出配置时剥离代理密码，避免凭据随配置文件外泄）。
    #[must_use]
    pub fn redacted_for_export(&self) -> Self {
        Self {
            schema_version: self.schema_version,
            proxy: self.proxy.redacted_clone(),
            download: self.download,
            mirror_routing_mode: self.mirror_routing_mode,
            mirror_rules: self.mirror_rules.clone(),
            builtin_mirrors_seeded: self.builtin_mirrors_seeded,
            seeded_builtin_ids: self.seeded_builtin_ids.clone(),
            remote_mirrors_revision: self.remote_mirrors_revision,
        }
    }

    /// 若档案低于当前 Schema 版本或存在未播种的新内置镜像 ID，则迁移并按 ID 幂等增补。
    ///
    /// - v1 / v2 升级时，定向移除未修改的旧内置 `ghproxy.net` 规则；
    /// - v3 升级至 v4 时：
    ///   - 若 `builtin-github-gh-proxy` 仍为未修改的 `https://gh-proxy.com`，平滑升级为
    ///     `https://gh-proxy.org/`（priority 50）；
    ///   - 若 `builtin-github-ghfast` 仍为未修改的 `https://ghfast.top` 且 priority 为 `20`，调整为 `90`；
    ///   - 若用户已手动清空或全部禁用内置镜像，则将当前全部内置 ID 标记为已播种，绝不强行复活；
    ///   - 完整保留用户自定义规则及对内置规则的任何手动修改、禁用或清空操作；
    /// - 对缺失 `seeded_builtin_ids` 的存量旧 v4 档案：
    ///   - 若已清空或全部禁用内置镜像，同样将当前全部内置 ID 标记为已播种，绝不注入新节点；
    ///   - 若仍保留已启用的内置镜像，先登记旧 5 条内置 ID 以避免复活已删旧节点，再按 ID 增补新节点（如 `v4`/`v6`）；
    /// - 最终统一通过 [`supplement_builtin_mirrors`] 仅追加从未出现在 `seeded_builtin_ids` 中的新 builtin ID；
    /// - 返回本次是否发生了迁移或播种变更。
    pub fn migrate_if_needed(&mut self) -> bool {
        let mut changed = false;
        let orig_version = self.schema_version;
        let builtins = UrlMirrorRule::builtin_github_mirrors();

        if orig_version < NETWORK_PROFILE_SCHEMA_VERSION_V3 {
            self.mirror_rules.retain(|rule| {
                !(rule.id == RETIRED_GHPROXY_NET_RULE_ID
                    && rule
                        .target
                        .trim()
                        .trim_end_matches('/')
                        .eq_ignore_ascii_case(RETIRED_GHPROXY_NET_TARGET_NORM))
            });
            changed = true;
        }

        if orig_version < NETWORK_PROFILE_SCHEMA_VERSION {
            for rule in &mut self.mirror_rules {
                if rule.id == LEGACY_GH_PROXY_RULE_ID
                    && rule
                        .target
                        .trim()
                        .trim_end_matches('/')
                        .eq_ignore_ascii_case(LEGACY_GH_PROXY_TARGET_NORM)
                {
                    rule.target = String::from("https://gh-proxy.org/");
                    rule.name = String::from("GitHub Mirror (Cloudflare · gh-proxy.org)");
                    if rule.priority == 10 {
                        rule.priority = 50;
                    }
                    rule.last_latency_ms = None;
                } else if rule.id == LEGACY_GHFAST_RULE_ID
                    && rule
                        .target
                        .trim()
                        .trim_end_matches('/')
                        .eq_ignore_ascii_case(LEGACY_GHFAST_TARGET_NORM)
                    && rule.priority == 20
                {
                    rule.priority = 90;
                }
            }

            self.schema_version = NETWORK_PROFILE_SCHEMA_VERSION;
            changed = true;
        }

        let has_enabled_builtin = self
            .mirror_rules
            .iter()
            .any(|rule| rule.is_builtin_github_mirror() && rule.enabled);

        // 若用户在旧版本（v3 或缺失 seeded_builtin_ids 的旧 v4）已清空或全部禁用内置镜像，
        // 将当前全部内置 ID 标记为已播种，绝不强行复活或注入新节点。
        if self.builtin_mirrors_seeded
            && !has_enabled_builtin
            && (orig_version < NETWORK_PROFILE_SCHEMA_VERSION || self.seeded_builtin_ids.is_empty())
        {
            for builtin in &builtins {
                self.seeded_builtin_ids.insert(builtin.id.clone());
            }
            changed = true;
        } else if orig_version == NETWORK_PROFILE_SCHEMA_VERSION
            && self.builtin_mirrors_seeded
            && self.seeded_builtin_ids.is_empty()
        {
            // 兼容缺失 seeded_builtin_ids 的活跃旧 v4 档案：先登记旧 5 条内置 ID，避免已删旧节点被复活
            for legacy_id in LEGACY_V4_BUILTIN_MIRROR_IDS {
                self.seeded_builtin_ids.insert(String::from(*legacy_id));
            }
            changed = true;
        }

        // 统一调用按 ID 幂等增补：首次播种与存量升级共用同一路径
        let before_seeded_len = self.seeded_builtin_ids.len();
        let added = supplement_builtin_mirrors(
            &mut self.mirror_rules,
            &mut self.seeded_builtin_ids,
            &builtins,
        );
        // 存量内置 GitHub 镜像规则幂等补齐 `api.github.com` 匹配主机（不覆盖用户自定义修改）
        for rule in &mut self.mirror_rules {
            if !rule.is_builtin_github_mirror() {
                continue;
            }
            let Some(template) = builtins.iter().find(|b| b.id == rule.id) else {
                continue;
            };
            let template_has_api = template
                .match_patterns
                .iter()
                .any(|p| p.eq_ignore_ascii_case("api.github.com"));
            let rule_has_api = rule
                .match_patterns
                .iter()
                .any(|p| p.eq_ignore_ascii_case("api.github.com"));
            if template_has_api && !rule_has_api {
                rule.match_patterns.push(String::from("api.github.com"));
                changed = true;
            }
        }
        if !self.builtin_mirrors_seeded {
            self.builtin_mirrors_seeded = true;
            changed = true;
        }
        if added > 0 || self.seeded_builtin_ids.len() != before_seeded_len {
            changed = true;
        }
        changed
    }

    /// 显式恢复全部内置公开 HTTPS GitHub 镜像预设，同时完整保留用户自行添加的自定义镜像规则。
    ///
    /// - 缺失的内置镜像会被补回，已被编辑或禁用的内置镜像会被重置为默认启用状态；
    /// - 所有非内置用户自定义规则均按原顺序与原属性保留在内置规则之后；
    /// - 返回恢复后的内置规则数量。
    pub fn restore_builtin_github_mirrors(&mut self) -> usize {
        let custom_rules: Vec<UrlMirrorRule> = self
            .mirror_rules
            .drain(..)
            .filter(|rule| !rule.is_builtin_github_mirror())
            .collect();
        let builtins = UrlMirrorRule::builtin_github_mirrors();
        let restored_count = builtins.len();
        self.seeded_builtin_ids = builtins.iter().map(|rule| rule.id.clone()).collect();
        self.mirror_rules = builtins;
        self.mirror_rules.extend(custom_rules);
        self.schema_version = NETWORK_PROFILE_SCHEMA_VERSION;
        self.builtin_mirrors_seeded = true;
        restored_count
    }

    /// 将已通过 Ed25519 验签的远程镜像目录应用到当前档案（严格防回滚，完整保留用户自定义规则）。
    ///
    /// - 若 `catalog.revision <= self.remote_mirrors_revision`，拒绝应用以防回滚攻击；
    /// - 保留所有非内置用户自定义规则；
    /// - 若用户此前显式禁用了某条同 ID 内置镜像，则保留其禁用状态；
    /// - 返回更新后的内置镜像规则数量。
    pub fn apply_signed_mirror_catalog(
        &mut self,
        catalog: &SignedMirrorCatalog,
    ) -> UpdaterResult<usize> {
        if catalog.revision <= self.remote_mirrors_revision {
            return Err(UpdaterError::InvalidConfig(format!(
                "remote mirror catalog revision {} is not newer than current revision {} (rollback rejected)",
                catalog.revision, self.remote_mirrors_revision
            )));
        }

        let mut disabled_builtin_ids = HashSet::new();
        let mut custom_count = 0usize;
        for rule in &self.mirror_rules {
            if rule.is_builtin_github_mirror() {
                if !rule.enabled {
                    disabled_builtin_ids.insert(rule.id.as_str());
                }
            } else {
                custom_count += 1;
            }
        }

        let total_rules = catalog.mirrors.len().saturating_add(custom_count);
        if total_rules > MAX_MIRROR_RULES {
            return Err(UpdaterError::InvalidConfig(format!(
                "applying remote mirror catalog would exceed max mirror rules ({total_rules} > {MAX_MIRROR_RULES})"
            )));
        }

        let mut next_rules = Vec::with_capacity(total_rules);
        let mut next_seeded_ids = self.seeded_builtin_ids.clone();
        for rule in &catalog.mirrors {
            let mut updated = rule.clone();
            updated.last_latency_ms = None;
            if disabled_builtin_ids.contains(updated.id.as_str()) {
                updated.enabled = false;
            }
            next_seeded_ids.insert(updated.id.clone());
            next_rules.push(updated);
        }
        next_rules.extend(
            self.mirror_rules
                .iter()
                .filter(|rule| !rule.is_builtin_github_mirror())
                .cloned(),
        );

        let applied_count = catalog.mirrors.len();
        let candidate = Self {
            schema_version: NETWORK_PROFILE_SCHEMA_VERSION,
            proxy: self.proxy.clone(),
            download: self.download,
            mirror_routing_mode: self.mirror_routing_mode,
            mirror_rules: next_rules,
            builtin_mirrors_seeded: true,
            seeded_builtin_ids: next_seeded_ids,
            remote_mirrors_revision: catalog.revision,
        };
        candidate.validate()?;

        *self = candidate;
        Ok(applied_count)
    }

    fn redacted_serialize_view(&self) -> RedactedNetworkProfileRef<'_> {
        RedactedNetworkProfileRef {
            schema_version: self.schema_version,
            proxy: self.proxy.redacted_clone(),
            download: self.download,
            mirror_routing_mode: self.mirror_routing_mode,
            mirror_rules: &self.mirror_rules,
            builtin_mirrors_seeded: self.builtin_mirrors_seeded,
            seeded_builtin_ids: &self.seeded_builtin_ids,
            remote_mirrors_revision: self.remote_mirrors_revision,
        }
    }

    /// 导出为脱敏 TOML 文本（已剥离代理密码）。
    pub fn export_toml_redacted(&self) -> UpdaterResult<String> {
        let serialized =
            toml::to_string_pretty(&self.redacted_serialize_view()).map_err(|err| {
                UpdaterError::InvalidConfig(format!("failed to serialize profile as TOML: {err}"))
            })?;
        check_profile_payload_len(serialized.len(), "serialized TOML network profile")?;
        Ok(serialized)
    }

    /// 导出为脱敏 JSON 文本（已剥离代理密码）。
    pub fn export_json_redacted(&self) -> UpdaterResult<String> {
        let serialized =
            serde_json::to_string_pretty(&self.redacted_serialize_view()).map_err(|err| {
                UpdaterError::InvalidConfig(format!("failed to serialize profile as JSON: {err}"))
            })?;
        check_profile_payload_len(serialized.len(), "serialized JSON network profile")?;
        Ok(serialized)
    }

    /// 序列化为用于本地 `0600` 受保护磁盘持久化的完整 TOML 文本。
    pub fn to_toml_persisted(&self) -> UpdaterResult<String> {
        let serialized = toml::to_string_pretty(self).map_err(|err| {
            UpdaterError::InvalidConfig(format!("failed to serialize profile for disk: {err}"))
        })?;
        check_profile_payload_len(serialized.len(), "serialized network profile")?;
        Ok(serialized)
    }

    /// 从 TOML 文本解析网络档案（强制体积上限校验，自动执行 Schema 迁移与一次性内置镜像播种）。
    pub fn from_toml_str(raw: &str) -> UpdaterResult<Self> {
        check_profile_payload_len(raw.len(), "TOML network profile")?;
        let mut profile: Self = toml::from_str(raw).map_err(|err| {
            UpdaterError::InvalidConfig(format!("failed to parse TOML network profile: {err}"))
        })?;
        profile.validate()?;
        if profile.migrate_if_needed() {
            profile.validate()?;
        }
        Ok(profile)
    }

    /// 从 JSON 文本解析网络档案（强制体积上限校验，自动执行 Schema 迁移与一次性内置镜像播种）。
    pub fn from_json_str(raw: &str) -> UpdaterResult<Self> {
        check_profile_payload_len(raw.len(), "JSON network profile")?;
        let mut profile: Self = serde_json::from_str(raw).map_err(|err| {
            UpdaterError::InvalidConfig(format!("failed to parse JSON network profile: {err}"))
        })?;
        profile.validate()?;
        if profile.migrate_if_needed() {
            profile.validate()?;
        }
        Ok(profile)
    }

    /// 自动识别 JSON 或 TOML 格式并导入网络档案。
    pub fn import_from_str(raw: &str) -> UpdaterResult<Self> {
        check_profile_payload_len(raw.len(), "imported network profile")?;
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            Self::from_json_str(trimmed)
        } else {
            Self::from_toml_str(trimmed)
        }
    }

    /// 批量校验档案中所有镜像规则并返回 `(rule_id, error)` 列表（供设置界面逐条高亮错误）。
    #[must_use]
    pub fn validate_mirror_rules(&self) -> Vec<(String, MirrorRuleValidationError)> {
        let mut errors = Vec::new();
        for rule in &self.mirror_rules {
            if let Err(err) = rule.validate_for_save() {
                errors.push((rule.id.clone(), err));
            }
        }
        errors
    }

    /// 校验网络档案版本号、代理配置、条目数量/字段长度上限与全部镜像规则合法性。
    pub fn validate(&self) -> UpdaterResult<()> {
        if self.schema_version < NETWORK_PROFILE_SCHEMA_VERSION_V1
            || self.schema_version > NETWORK_PROFILE_SCHEMA_VERSION
        {
            return Err(UpdaterError::InvalidConfig(format!(
                "unsupported network profile schema_version: {}",
                self.schema_version
            )));
        }

        self.proxy.validate()?;
        if self.proxy.manual.host.len() > MAX_PROXY_HOST_LEN {
            return Err(UpdaterError::InvalidConfig(format!(
                "manual proxy host exceeds max length ({} > {MAX_PROXY_HOST_LEN} bytes)",
                self.proxy.manual.host.len()
            )));
        }
        if contains_control_chars(&self.proxy.manual.host) {
            return Err(UpdaterError::InvalidConfig(String::from(
                "manual proxy host cannot contain control characters",
            )));
        }
        if let Some(auth) = &self.proxy.manual.auth {
            if auth.username.len() > MAX_PROXY_AUTH_FIELD_LEN {
                return Err(UpdaterError::InvalidConfig(format!(
                    "proxy username exceeds max length ({} > {MAX_PROXY_AUTH_FIELD_LEN} bytes)",
                    auth.username.len()
                )));
            }
            if contains_control_chars(&auth.username) {
                return Err(UpdaterError::InvalidConfig(String::from(
                    "proxy username cannot contain control characters",
                )));
            }
            if let Some(password) = &auth.password {
                if password.len() > MAX_PROXY_AUTH_FIELD_LEN {
                    return Err(UpdaterError::InvalidConfig(format!(
                        "proxy password exceeds max length ({} > {MAX_PROXY_AUTH_FIELD_LEN} bytes)",
                        password.len()
                    )));
                }
                if contains_control_chars(password) {
                    return Err(UpdaterError::InvalidConfig(String::from(
                        "proxy password cannot contain control characters",
                    )));
                }
            }
        }
        if self.proxy.no_proxy.len() > MAX_NO_PROXY_ENTRIES {
            return Err(UpdaterError::InvalidConfig(format!(
                "proxy no_proxy exceeds max entries ({} > {MAX_NO_PROXY_ENTRIES})",
                self.proxy.no_proxy.len()
            )));
        }
        for entry in &self.proxy.no_proxy {
            if entry.len() > MAX_NO_PROXY_ENTRY_LEN {
                return Err(UpdaterError::InvalidConfig(format!(
                    "proxy no_proxy entry exceeds max length ({} > {MAX_NO_PROXY_ENTRY_LEN} bytes)",
                    entry.len()
                )));
            }
            if contains_control_chars(entry) {
                return Err(UpdaterError::InvalidConfig(String::from(
                    "proxy no_proxy entry cannot contain control characters",
                )));
            }
        }

        if self.seeded_builtin_ids.len() > MAX_SEEDED_BUILTIN_IDS {
            return Err(UpdaterError::InvalidConfig(format!(
                "seeded_builtin_ids exceeds max entries ({} > {MAX_SEEDED_BUILTIN_IDS})",
                self.seeded_builtin_ids.len()
            )));
        }
        for seeded_id in &self.seeded_builtin_ids {
            if seeded_id.trim().is_empty()
                || seeded_id.len() > MAX_MIRROR_RULE_ID_LEN
                || contains_control_chars(seeded_id)
            {
                return Err(UpdaterError::InvalidConfig(format!(
                    "invalid seeded_builtin_ids entry `{seeded_id}`"
                )));
            }
        }

        if self.mirror_rules.len() > MAX_MIRROR_RULES {
            return Err(UpdaterError::InvalidConfig(format!(
                "mirror_rules exceeds max entries ({} > {MAX_MIRROR_RULES})",
                self.mirror_rules.len()
            )));
        }

        let mut seen_ids = HashSet::with_capacity(self.mirror_rules.len());
        for rule in &self.mirror_rules {
            let trimmed_id = rule.id.trim();
            if trimmed_id.is_empty() {
                return Err(UpdaterError::InvalidConfig(String::from(
                    "mirror rule id cannot be empty",
                )));
            }
            if rule.id.len() > MAX_MIRROR_RULE_ID_LEN || contains_control_chars(&rule.id) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "invalid mirror rule id `{}` (max {MAX_MIRROR_RULE_ID_LEN} bytes, no control chars)",
                    rule.id
                )));
            }
            if !seen_ids.insert(trimmed_id) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "duplicate mirror rule id `{trimmed_id}`"
                )));
            }
            if rule.name.len() > MAX_MIRROR_RULE_NAME_LEN || contains_control_chars(&rule.name) {
                return Err(UpdaterError::InvalidConfig(format!(
                    "invalid mirror rule `{}` name (max {MAX_MIRROR_RULE_NAME_LEN} bytes, no control chars)",
                    rule.id
                )));
            }
            if rule.target.len() > MAX_MIRROR_RULE_TARGET_LEN
                || contains_control_chars(&rule.target)
            {
                return Err(UpdaterError::InvalidConfig(format!(
                    "invalid mirror rule `{}` target (max {MAX_MIRROR_RULE_TARGET_LEN} bytes, no control chars)",
                    rule.id
                )));
            }
            if rule.match_patterns.len() > MAX_MIRROR_RULE_MATCH_PATTERNS {
                return Err(UpdaterError::InvalidConfig(format!(
                    "mirror rule `{}` match_patterns exceeds max entries ({} > {MAX_MIRROR_RULE_MATCH_PATTERNS})",
                    rule.id,
                    rule.match_patterns.len()
                )));
            }
            for pattern in &rule.match_patterns {
                if pattern.len() > MAX_MIRROR_PATTERN_LEN || contains_control_chars(pattern) {
                    return Err(UpdaterError::InvalidConfig(format!(
                        "invalid match pattern in mirror rule `{}` (max {MAX_MIRROR_PATTERN_LEN} bytes, no control chars)",
                        rule.id
                    )));
                }
            }
            if let Err(err) = rule.validate_for_save() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "invalid mirror rule `{}`: {}",
                    rule.id, err
                )));
            }
        }
        Ok(())
    }
}

/// 解析共享网络档案的 OS 标准路径。
///
/// 优先级：
/// 1. 环境变量 `UNBOUND_UI_NETWORK_PROFILE`（直接文件路径覆写）；
/// 2. 显式 `namespace` 参数 > 环境变量 `UNBOUND_UI_NETWORK_NAMESPACE` > 默认 `"unbound-ui"`；
/// 3. Windows 使用 `%APPDATA%/<namespace>/network.toml`，
///    Linux/macOS 优先 `$XDG_CONFIG_HOME/<namespace>/network.toml`，回退 `$HOME/.config/<namespace>/network.toml`。
#[must_use]
pub fn resolve_shared_profile_path(namespace_override: Option<&str>) -> PathBuf {
    if let Ok(explicit) = env::var(ENV_NETWORK_PROFILE_PATH) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let namespace = namespace_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            env::var(ENV_NETWORK_NAMESPACE)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| String::from(DEFAULT_NETWORK_NAMESPACE));

    config_root_dir()
        .join(namespace)
        .join(NETWORK_PROFILE_FILE_NAME)
}

fn config_root_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("AppData").join("Roaming");
            }
        }
        env::temp_dir()
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Ok(home) = env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join(".config");
            }
        }
        env::temp_dir()
    }
}

fn contains_control_chars(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn check_profile_payload_len(len: usize, label: &str) -> UpdaterResult<()> {
    if len > MAX_NETWORK_PROFILE_BYTES {
        return Err(UpdaterError::InvalidConfig(format!(
            "{label} exceeds max size ({len} > {MAX_NETWORK_PROFILE_BYTES} bytes)"
        )));
    }
    Ok(())
}

#[cfg(unix)]
const fn unix_o_nofollow_flag() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
    ))]
    {
        0o400000
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o100000
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "riscv64",
                target_arch = "aarch64",
                target_arch = "arm"
            )
        ),
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        0
    }
}

fn ensure_writable_non_symlink_target(path: &Path) -> UpdaterResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "refusing to write through symlink `{}`",
                    path.display()
                )));
            }
            if meta.is_dir() {
                return Err(UpdaterError::InvalidConfig(format!(
                    "refusing to overwrite directory `{}` with a file",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(UpdaterError::Io(err)),
    }
}

/// 不跟随符号链接且带严格字节上限的文件读取（供配置与本地缓存安全复用）。
pub(crate) fn read_file_bounded_no_symlink(
    path: &Path,
    max_bytes: usize,
) -> UpdaterResult<(Vec<u8>, Option<SystemTime>, u64)> {
    let lstat = fs::symlink_metadata(path)?;
    if lstat.file_type().is_symlink() {
        return Err(UpdaterError::InvalidConfig(format!(
            "refusing to read from symlink `{}`",
            path.display()
        )));
    }
    if !lstat.is_file() {
        return Err(UpdaterError::InvalidConfig(format!(
            "refusing to read non-regular file `{}`",
            path.display()
        )));
    }
    if lstat.len() > max_bytes as u64 {
        return Err(UpdaterError::InvalidConfig(format!(
            "file `{}` exceeds max size ({} > {max_bytes} bytes)",
            path.display(),
            lstat.len()
        )));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let nofollow = unix_o_nofollow_flag();
        if nofollow != 0 {
            opts.custom_flags(nofollow);
        }
    }

    let file = opts.open(path).map_err(|err| {
        if fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            UpdaterError::InvalidConfig(format!(
                "refusing to read from symlink `{}`",
                path.display()
            ))
        } else {
            UpdaterError::Io(err)
        }
    })?;

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(UpdaterError::InvalidConfig(format!(
            "refusing to read non-regular file `{}`",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != lstat.dev() || meta.ino() != lstat.ino() {
            return Err(UpdaterError::InvalidConfig(format!(
                "file `{}` changed unexpectedly during open",
                path.display()
            )));
        }
    }
    if meta.len() > max_bytes as u64 {
        return Err(UpdaterError::InvalidConfig(format!(
            "file `{}` exceeds max size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        )));
    }

    let cap = usize::try_from(meta.len())
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut bytes = Vec::with_capacity(cap);
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(UpdaterError::InvalidConfig(format!(
            "file `{}` exceeds max size (> {max_bytes} bytes)",
            path.display()
        )));
    }

    let mtime = meta.modified().ok();
    let len = bytes.len() as u64;
    Ok((bytes, mtime, len))
}

fn read_to_string_bounded_no_symlink(
    path: &Path,
    max_bytes: usize,
) -> UpdaterResult<(String, Option<SystemTime>, u64)> {
    let (bytes, mtime, len) = read_file_bounded_no_symlink(path, max_bytes)?;
    let text = String::from_utf8(bytes).map_err(|err| {
        UpdaterError::InvalidConfig(format!(
            "network profile `{}` is not valid UTF-8: {err}",
            path.display()
        ))
    })?;
    Ok((text, mtime, len))
}

/// 将内容以同目录临时文件 + `sync_all` + Unix `0600` 权限 + 拒绝符号链接 + 原子 `rename` 写入目标路径。
pub fn write_file_atomic_private(path: &Path, content: &[u8]) -> UpdaterResult<()> {
    ensure_writable_non_symlink_target(path)?;

    let parent = path.parent().ok_or_else(|| {
        UpdaterError::InvalidConfig(format!(
            "cannot resolve parent directory for `{}`",
            path.display()
        ))
    })?;
    fs::create_dir_all(parent)?;

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(NETWORK_PROFILE_FILE_NAME);
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> UpdaterResult<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            let nofollow = unix_o_nofollow_flag();
            if nofollow != 0 {
                opts.custom_flags(nofollow);
            }
        }
        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = ensure_writable_non_symlink_target(path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Windows 上 fs::rename 目标存在时可能返回 AlreadyExists，做兼容原子替换
    #[cfg(windows)]
    {
        if let Err(rename_err) = fs::rename(&tmp_path, path) {
            let existing_non_symlink = fs::symlink_metadata(path)
                .map(|meta| !meta.file_type().is_symlink() && !meta.is_dir())
                .unwrap_or(false);
            if existing_non_symlink {
                let _ = fs::remove_file(path);
                if let Err(retry_err) = fs::rename(&tmp_path, path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(UpdaterError::Io(retry_err));
                }
            } else {
                let _ = fs::remove_file(&tmp_path);
                return Err(UpdaterError::Io(rename_err));
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(UpdaterError::Io(err));
        }
    }

    Ok(())
}

/// 支持两层继承与 `mtime` 惰性热重载的网络档案存储管理器。
///
/// 不启动任何常驻文件监听线程；在打开网络设置页或发起出站请求前调用
/// [`NetworkProfileStore::reload_if_changed`] 即可按需检测并热重载。
#[derive(Debug, Clone)]
pub struct NetworkProfileStore {
    shared_path: PathBuf,
    app_override_path: Option<PathBuf>,
    mode: NetworkProfileMode,
    cached_profile: SharedNetworkProfile,
    cached_mtime: Option<SystemTime>,
    cached_len: Option<u64>,
    cached_source_path: Option<PathBuf>,
}

impl NetworkProfileStore {
    /// 使用指定共享路径、可选应用覆盖路径与初始继承模式构造存储管理器。
    #[must_use]
    pub fn new(
        shared_path: PathBuf,
        app_override_path: Option<PathBuf>,
        mode: NetworkProfileMode,
    ) -> Self {
        Self {
            shared_path,
            app_override_path,
            mode,
            cached_profile: SharedNetworkProfile::default(),
            cached_mtime: None,
            cached_len: None,
            cached_source_path: None,
        }
    }

    /// 使用 OS 默认共享路径（`unbound-ui/network.toml`）构造存储管理器。
    #[must_use]
    pub fn with_default_shared(app_override_path: Option<PathBuf>) -> Self {
        Self::new(
            resolve_shared_profile_path(None),
            app_override_path,
            NetworkProfileMode::InheritShared,
        )
    }

    /// 获取当前继承模式。
    #[must_use]
    pub const fn mode(&self) -> NetworkProfileMode {
        self.mode
    }

    /// 切换继承模式（`InheritShared` 或 `AppOverride`），并失效当前缓存以便下次读取生效。
    pub fn set_mode(&mut self, mode: NetworkProfileMode) {
        if self.mode != mode {
            self.mode = mode;
            self.cached_mtime = None;
            self.cached_len = None;
            self.cached_source_path = None;
        }
    }

    /// 返回当前生效档案对应的磁盘文件路径。
    #[must_use]
    pub fn active_path(&self) -> &Path {
        match self.mode {
            NetworkProfileMode::InheritShared => &self.shared_path,
            NetworkProfileMode::AppOverride => self
                .app_override_path
                .as_deref()
                .unwrap_or(&self.shared_path),
        }
    }

    /// 返回共享档案路径。
    #[must_use]
    pub fn shared_path(&self) -> &Path {
        &self.shared_path
    }

    /// 返回应用独立覆盖档案路径（若有）。
    #[must_use]
    pub fn app_override_path(&self) -> Option<&Path> {
        self.app_override_path.as_deref()
    }

    /// 获取最近一次缓存的网络档案快照（不触发磁盘读取）。
    #[must_use]
    pub fn cached(&self) -> &SharedNetworkProfile {
        &self.cached_profile
    }

    /// 基于文件 `mtime` 与文件长度惰性热重载当前生效档案（不跟随符号链接且受体积硬上限约束）。
    ///
    /// 返回 `(当前生效档案引用, 本次是否实际触发了磁盘重载)`：
    /// - 若目标文件不存在，返回默认档案并重置缓存；
    /// - 若路径、`mtime` 与字节长度均未变化，直接复用内存缓存，零磁盘读取且零额外堆分配。
    pub fn reload_if_changed(&mut self) -> UpdaterResult<(&SharedNetworkProfile, bool)> {
        let metadata = {
            let active = self.active_path();
            match fs::symlink_metadata(active) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let same_source = self.cached_source_path.as_deref() == Some(active);
                    let changed =
                        !same_source || self.cached_mtime.is_some() || self.cached_len.is_some();
                    if changed {
                        let active_owned = active.to_path_buf();
                        self.cached_profile = SharedNetworkProfile::default();
                        self.cached_mtime = None;
                        self.cached_len = None;
                        self.cached_source_path = Some(active_owned);
                    }
                    return Ok((&self.cached_profile, changed));
                }
                Err(err) => return Err(UpdaterError::Io(err)),
            }
        };

        if metadata.file_type().is_symlink() {
            return Err(UpdaterError::InvalidConfig(format!(
                "refusing to load network profile from symlink `{}`",
                self.active_path().display()
            )));
        }
        if !metadata.is_file() {
            return Err(UpdaterError::InvalidConfig(format!(
                "refusing to load network profile from non-regular file `{}`",
                self.active_path().display()
            )));
        }
        if metadata.len() > MAX_NETWORK_PROFILE_BYTES as u64 {
            return Err(UpdaterError::InvalidConfig(format!(
                "network profile `{}` exceeds max size ({} > {MAX_NETWORK_PROFILE_BYTES} bytes)",
                self.active_path().display(),
                metadata.len()
            )));
        }

        let mtime = metadata.modified().ok();
        let file_len = metadata.len();
        let same_source = self.cached_source_path.as_deref() == Some(self.active_path());
        if same_source
            && mtime.is_some()
            && self.cached_mtime == mtime
            && self.cached_len == Some(file_len)
        {
            return Ok((&self.cached_profile, false));
        }

        let (raw, read_mtime, read_len) =
            read_to_string_bounded_no_symlink(self.active_path(), MAX_NETWORK_PROFILE_BYTES)?;
        let parsed = SharedNetworkProfile::from_toml_str(&raw)?;
        self.cached_profile = parsed;
        self.cached_mtime = read_mtime.or(mtime);
        self.cached_len = Some(read_len);
        if !same_source {
            self.cached_source_path = Some(self.active_path().to_path_buf());
        }
        Ok((&self.cached_profile, true))
    }

    /// 原子保存网络档案至当前生效路径（受 `mode` 控制写入共享档案或应用覆盖档案，拒绝跟随符号链接）。
    pub fn save_active(&mut self, profile: &SharedNetworkProfile) -> UpdaterResult<()> {
        profile.validate()?;
        let serialized = profile.to_toml_persisted()?;
        let active = self.active_path();
        write_file_atomic_private(active, serialized.as_bytes())?;
        let new_mtime = fs::symlink_metadata(active)
            .ok()
            .and_then(|meta| meta.modified().ok());
        let same_source = self.cached_source_path.as_deref() == Some(active);
        let new_source = if same_source {
            None
        } else {
            Some(active.to_path_buf())
        };
        self.cached_profile = profile.clone();
        self.cached_mtime = new_mtime;
        self.cached_len = Some(serialized.len() as u64);
        if let Some(source) = new_source {
            self.cached_source_path = Some(source);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::mirror::{BUILTIN_GITHUB_MIRROR_ID_PREFIX, MirrorRuleMode};
    use crate::network::proxy::{ManualProxyEndpoint, ProxyAuth, ProxyMode, ProxyProtocol};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "unbound-updater-profile-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_profile_is_v4_and_seeds_builtin_github_mirrors_once() {
        let profile = SharedNetworkProfile::default();
        assert_eq!(profile.schema_version, NETWORK_PROFILE_SCHEMA_VERSION);
        assert_eq!(profile.schema_version, 4);
        assert_eq!(profile.download.mode, DownloadConcurrencyMode::Adaptive);
        assert_eq!(profile.download.adaptive_max_threads, 0);
        assert_eq!(profile.download.manual_threads, 1);
        assert_eq!(
            profile.download.resolve_concurrency(),
            ResolvedDownloadConcurrency::Adaptive {
                max_connections: NetworkDownloadConfig::auto_adaptive_max_threads()
            }
        );
        assert!(profile.builtin_mirrors_seeded);
        assert_eq!(profile.mirror_rules.len(), 7);
        assert_eq!(profile.seeded_builtin_ids.len(), 7);
        assert!(
            profile
                .mirror_rules
                .iter()
                .all(|rule| rule.builtin && rule.id.starts_with(BUILTIN_GITHUB_MIRROR_ID_PREFIX))
        );
    }

    #[test]
    fn v1_profile_migrates_to_v3_and_seeds_once_while_preserving_custom_rules() {
        let v1_toml = r#"
schema_version = 1

[download]
mode = "adaptive"

[proxy]
mode = "direct"
timeout_secs = 45

[[mirror_rules]]
id = "custom-corp-mirror"
name = "Custom Corp Mirror"
enabled = true
mode = "host_replace"
match_patterns = ["assets.example.com"]
target = "https://mirror.example.com"
priority = 5
bypass_proxy = true
fallback_to_origin = true
"#;

        let migrated = SharedNetworkProfile::from_toml_str(v1_toml).unwrap();
        assert_eq!(migrated.schema_version, 4);
        assert!(migrated.builtin_mirrors_seeded);
        assert_eq!(migrated.proxy.mode, ProxyMode::Direct);
        assert_eq!(migrated.proxy.timeout_secs, 45);
        assert_eq!(migrated.mirror_rules.len(), 8);
        assert_eq!(migrated.mirror_rules[0].id, "custom-corp-mirror");
        assert!(!migrated.mirror_rules[0].builtin);
        assert_eq!(
            migrated
                .mirror_rules
                .iter()
                .filter(|r| r.is_builtin_github_mirror())
                .count(),
            7
        );

        // JSON 格式的 v1 档案同样应迁移并播种一次
        let v1_json = r#"{"schema_version": 1, "download": {"mode": "adaptive"}, "proxy": {"mode": "auto"}, "mirror_rules": []}"#;
        let migrated_json = SharedNetworkProfile::from_json_str(v1_json).unwrap();
        assert_eq!(migrated_json.schema_version, 4);
        assert!(migrated_json.builtin_mirrors_seeded);
        assert_eq!(migrated_json.mirror_rules.len(), 7);
    }

    #[test]
    fn v2_to_v3_migration_removes_unmodified_ghproxy_net_and_preserves_user_edits() {
        let v2_toml = r#"
schema_version = 2
builtin_mirrors_seeded = true

[download]
mode = "adaptive"

[proxy]
mode = "auto"
timeout_secs = 30

[[mirror_rules]]
id = "builtin-github-gh-proxy"
name = "GitHub Mirror (gh-proxy.com)"
enabled = true
mode = "prefix_wrap"
match_patterns = ["github.com"]
target = "https://gh-proxy.com/"
priority = 10
bypass_proxy = true
fallback_to_origin = true
builtin = true

[[mirror_rules]]
id = "builtin-github-ghproxy-net"
name = "GitHub Mirror (ghproxy.net)"
enabled = true
mode = "prefix_wrap"
match_patterns = ["github.com"]
target = "HTTPS://GHPROXY.NET///"
priority = 30
bypass_proxy = true
fallback_to_origin = true
builtin = true

[[mirror_rules]]
id = "custom-ghproxy-net"
name = "User Custom ghproxy.net"
enabled = true
mode = "prefix_wrap"
match_patterns = ["github.com"]
target = "https://ghproxy.net/"
priority = 40
bypass_proxy = true
fallback_to_origin = true
builtin = false
"#;

        let migrated = SharedNetworkProfile::from_toml_str(v2_toml).unwrap();
        assert_eq!(migrated.schema_version, 4);
        assert!(migrated.builtin_mirrors_seeded);
        // 未修改的内置 ghproxy.net 已被移除，用户自定义规则完整保留，
        // 活跃 v2 -> v4 升级按 ID 幂等补齐新增内置节点（共 7 个内置 + 1 个自定义）
        let ids: Vec<&str> = migrated
            .mirror_rules
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "builtin-github-gh-proxy",
                "custom-ghproxy-net",
                "builtin-github-gh-proxy-hk",
                "builtin-github-gh-proxy-v4",
                "builtin-github-gh-proxy-v6",
                "builtin-github-gh-proxy-edgeone",
                "builtin-github-gh-proxy-cdn",
                "builtin-github-ghfast",
            ]
        );
        assert_eq!(migrated.mirror_rules[0].target, "https://gh-proxy.org/");

        // 若用户修改过 builtin-github-ghproxy-net 的 target，则迁移时必须完整保留
        let v2_edited_toml = r#"
schema_version = 2
builtin_mirrors_seeded = true

[download]
mode = "adaptive"

[[mirror_rules]]
id = "builtin-github-ghproxy-net"
name = "My Repurposed Mirror"
enabled = true
mode = "prefix_wrap"
match_patterns = ["github.com"]
target = "https://my-private-mirror.example/"
priority = 15
bypass_proxy = true
fallback_to_origin = true
builtin = true
"#;
        let migrated_edited = SharedNetworkProfile::from_toml_str(v2_edited_toml).unwrap();
        assert_eq!(migrated_edited.schema_version, 4);
        assert_eq!(
            migrated_edited.mirror_rules[0].id,
            "builtin-github-ghproxy-net"
        );
        assert_eq!(
            migrated_edited.mirror_rules[0].target,
            "https://my-private-mirror.example/"
        );
    }

    #[test]
    fn user_edits_disable_or_deletion_of_builtin_mirrors_are_not_resurrected_on_reload() {
        let dir = unique_temp_dir("respect-user-edits");
        let shared = dir.join("network.toml");
        let mut store =
            NetworkProfileStore::new(shared.clone(), None, NetworkProfileMode::InheritShared);

        // 从默认 v4 档案出发：删除第 1 条内置规则，禁用并修改第 2 条内置规则
        let mut profile = SharedNetworkProfile::default();
        profile.mirror_rules.remove(0);
        profile.mirror_rules[0].enabled = false;
        profile.mirror_rules[0].name = String::from("Renamed Builtin");
        profile.mirror_rules[0].priority = 99;
        store.save_active(&profile).unwrap();

        // 使用全新 store 从磁盘冷加载，确认已删除规则不会复活，编辑与禁用状态完全保留
        let mut fresh_store =
            NetworkProfileStore::new(shared, None, NetworkProfileMode::InheritShared);
        let (loaded, reloaded) = fresh_store.reload_if_changed().unwrap();
        assert!(reloaded);
        assert_eq!(loaded.schema_version, 4);
        assert!(loaded.builtin_mirrors_seeded);
        assert_eq!(loaded.mirror_rules.len(), 6);
        assert!(!loaded.mirror_rules[0].enabled);
        assert_eq!(loaded.mirror_rules[0].name, "Renamed Builtin");
        assert_eq!(loaded.mirror_rules[0].priority, 99);

        // 即使全部删除后重新加载，也绝不强行复活
        let mut empty_profile = loaded.clone();
        empty_profile.mirror_rules.clear();
        let toml_text = empty_profile.to_toml_persisted().unwrap();
        let reparsed = SharedNetworkProfile::from_toml_str(&toml_text).unwrap();
        assert!(reparsed.builtin_mirrors_seeded);
        assert!(reparsed.mirror_rules.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_builtin_github_mirrors_resets_builtins_and_keeps_custom_rules() {
        let mut profile = SharedNetworkProfile::default();
        // 删除 1 条内置镜像、修改并禁用另 1 条，并添加 2 条用户自定义规则
        profile.mirror_rules.remove(0);
        profile.mirror_rules[0].enabled = false;
        profile.mirror_rules[0].target = String::from("https://modified.example/");
        profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("user-rule-1"),
            name: String::from("User Rule 1"),
            enabled: true,
            mode: MirrorRuleMode::HostReplace,
            match_patterns: vec![String::from("files.example.org")],
            target: String::from("https://cdn1.example.org"),
            priority: 50,
            bypass_proxy: false,
            fallback_to_origin: true,
            last_latency_ms: Some(42),
            builtin: false,
        });
        profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("user-rule-2"),
            name: String::from("User Rule 2"),
            enabled: false,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("github.com")],
            target: String::from("https://my-private-mirror.example/"),
            priority: 60,
            bypass_proxy: true,
            fallback_to_origin: false,
            last_latency_ms: None,
            builtin: false,
        });

        let restored = profile.restore_builtin_github_mirrors();
        assert_eq!(restored, 7);
        assert_eq!(profile.schema_version, 4);
        assert!(profile.builtin_mirrors_seeded);
        assert_eq!(profile.seeded_builtin_ids.len(), 7);
        assert_eq!(profile.mirror_rules.len(), 9);

        // 前 7 条为干净的默认内置镜像
        let expected_builtins = UrlMirrorRule::builtin_github_mirrors();
        assert_eq!(&profile.mirror_rules[0..7], expected_builtins.as_slice());
        // 后 2 条为用户自定义规则，完整保留
        assert_eq!(profile.mirror_rules[7].id, "user-rule-1");
        assert_eq!(profile.mirror_rules[7].last_latency_ms, Some(42));
        assert_eq!(profile.mirror_rules[8].id, "user-rule-2");
        assert!(!profile.mirror_rules[8].enabled);
    }

    #[test]
    fn atomic_save_sets_unix_0600_and_hot_reloads_on_mtime_change() {
        let dir = unique_temp_dir("atomic-reload");
        let shared = dir.join("network.toml");
        let override_path = dir.join("app-network.toml");

        let mut store = NetworkProfileStore::new(
            shared.clone(),
            Some(override_path.clone()),
            NetworkProfileMode::InheritShared,
        );

        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Manual;
        profile.proxy.manual = ManualProxyEndpoint {
            protocol: ProxyProtocol::Socks5,
            host: String::from("127.0.0.1"),
            port: 1080,
            auth: Some(ProxyAuth::new("tester", "secret-pass")),
        };
        profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("m1"),
            name: String::from("Mirror 1"),
            enabled: true,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("origin.example")],
            target: String::from("https://mirror.example/"),
            priority: 10,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        });

        store.save_active(&profile).unwrap();
        assert!(shared.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "shared profile must be created with 0600 perms"
            );
        }

        // 紧接着调用 reload_if_changed 应命中缓存不重复读盘
        let (_, reloaded_immediately) = store.reload_if_changed().unwrap();
        assert!(!reloaded_immediately);

        // 模拟另一进程更新磁盘文件（显式推进 mtime 或延时后覆写）
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut external_profile = profile.clone();
        external_profile.proxy.timeout_secs = 90;
        let toml_text = external_profile.to_toml_persisted().unwrap();
        write_file_atomic_private(&shared, toml_text.as_bytes()).unwrap();

        let (reloaded_profile, reloaded) = store.reload_if_changed().unwrap();
        assert!(reloaded);
        assert_eq!(reloaded_profile.proxy.timeout_secs, 90);

        // 切换至 AppOverride 应读取独立覆盖档案（不存在时回退默认）
        store.set_mode(NetworkProfileMode::AppOverride);
        let (override_profile, _) = store.reload_if_changed().unwrap();
        assert_eq!(override_profile.proxy.mode, ProxyMode::Auto);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_toml_and_json_strip_proxy_password_and_roundtrip() {
        let mut profile = SharedNetworkProfile::default();
        profile.proxy.mode = ProxyMode::Manual;
        profile.proxy.manual = ManualProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: String::from("proxy.example.com"),
            port: 8080,
            auth: Some(ProxyAuth::new("alice", "never-export-me")),
        };

        let toml_out = profile.export_toml_redacted().unwrap();
        let json_out = profile.export_json_redacted().unwrap();
        assert!(!toml_out.contains("never-export-me"));
        assert!(!json_out.contains("never-export-me"));
        assert!(toml_out.contains("alice"));
        assert!(json_out.contains("alice"));

        let parsed_toml = SharedNetworkProfile::import_from_str(&toml_out).unwrap();
        let parsed_json = SharedNetworkProfile::import_from_str(&json_out).unwrap();
        assert_eq!(parsed_toml, parsed_json);
        assert_eq!(
            parsed_json.proxy.manual.auth.as_ref().unwrap().password,
            None
        );
    }

    #[test]
    fn v3_to_v4_migration_upgrades_untouched_builtins_and_respects_user_clearing() {
        let v3_default_toml = r#"
schema_version = 3
builtin_mirrors_seeded = true

[download]
mode = "adaptive"

[[mirror_rules]]
id = "builtin-github-gh-proxy"
name = "GitHub Mirror (gh-proxy.com)"
enabled = true
mode = "prefix_wrap"
match_patterns = ["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com", "raw.githubusercontent.com"]
target = "https://gh-proxy.com/"
priority = 10
bypass_proxy = true
fallback_to_origin = true
builtin = true

[[mirror_rules]]
id = "builtin-github-ghfast"
name = "GitHub Mirror (ghfast.top)"
enabled = true
mode = "prefix_wrap"
match_patterns = ["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com", "raw.githubusercontent.com"]
target = "https://ghfast.top/"
priority = 20
bypass_proxy = true
fallback_to_origin = true
builtin = true
"#;
        let migrated = SharedNetworkProfile::from_toml_str(v3_default_toml).unwrap();
        assert_eq!(migrated.schema_version, 4);
        assert_eq!(migrated.mirror_routing_mode, MirrorRoutingMode::Auto);
        // 活跃 v3 直接升级至 v4 时，应完整补齐 hk/edgeone/cdn 与 v4/v6，共 7 条内置规则
        assert_eq!(migrated.mirror_rules.len(), 7);
        assert_eq!(migrated.seeded_builtin_ids.len(), 7);
        let cf = migrated
            .mirror_rules
            .iter()
            .find(|r| r.id == "builtin-github-gh-proxy")
            .unwrap();
        assert_eq!(cf.target, "https://gh-proxy.org/");
        assert_eq!(cf.priority, 50);
        let ghfast = migrated
            .mirror_rules
            .iter()
            .find(|r| r.id == "builtin-github-ghfast")
            .unwrap();
        assert_eq!(ghfast.priority, 90);
        for expected_id in [
            "builtin-github-gh-proxy-hk",
            "builtin-github-gh-proxy-edgeone",
            "builtin-github-gh-proxy-cdn",
            "builtin-github-gh-proxy-v4",
            "builtin-github-gh-proxy-v6",
        ] {
            assert!(
                migrated.mirror_rules.iter().any(|r| r.id == expected_id),
                "missing builtin mirror after v3 -> v4 upgrade: {expected_id}"
            );
        }

        // 重复执行 migrate_if_needed 必须严格幂等
        let mut idempotent = migrated.clone();
        assert!(!idempotent.migrate_if_needed());
        assert_eq!(idempotent, migrated);

        // 若用户在 v3 中已清空内置镜像，升级至 v4 时绝不强行复活
        let v3_cleared_toml = r#"
schema_version = 3
builtin_mirrors_seeded = true
mirror_rules = []

[download]
mode = "adaptive"
"#;
        let cleared = SharedNetworkProfile::from_toml_str(v3_cleared_toml).unwrap();
        assert_eq!(cleared.schema_version, 4);
        assert!(cleared.mirror_rules.is_empty());
        assert_eq!(cleared.seeded_builtin_ids.len(), 7);
    }

    #[test]
    fn legacy_v4_cleared_or_all_disabled_does_not_inject_new_builtins() {
        let legacy_v4_cleared_toml = r#"
schema_version = 4
builtin_mirrors_seeded = true
mirror_rules = []

[download]
mode = "adaptive"
"#;
        let cleared = SharedNetworkProfile::from_toml_str(legacy_v4_cleared_toml).unwrap();
        assert_eq!(cleared.schema_version, 4);
        assert!(cleared.mirror_rules.is_empty());
        assert_eq!(cleared.seeded_builtin_ids.len(), 7);

        let legacy_v4_all_disabled_toml = r#"
schema_version = 4
builtin_mirrors_seeded = true

[download]
mode = "adaptive"

[[mirror_rules]]
id = "builtin-github-gh-proxy"
name = "GitHub Mirror (Cloudflare · gh-proxy.org)"
enabled = false
mode = "prefix_wrap"
match_patterns = ["github.com"]
target = "https://gh-proxy.org/"
priority = 50
bypass_proxy = true
fallback_to_origin = true
builtin = true
"#;
        let disabled = SharedNetworkProfile::from_toml_str(legacy_v4_all_disabled_toml).unwrap();
        assert_eq!(disabled.schema_version, 4);
        assert_eq!(disabled.mirror_rules.len(), 1);
        assert!(!disabled.mirror_rules[0].enabled);
        assert_eq!(disabled.seeded_builtin_ids.len(), 7);
    }

    #[test]
    fn apply_signed_mirror_catalog_preserves_custom_rules_and_rejects_rollback() {
        let mut profile = SharedNetworkProfile::default();
        profile.mirror_rules[0].enabled = false;
        let disabled_id = profile.mirror_rules[0].id.clone();

        let custom = UrlMirrorRule {
            id: "custom-corp".to_string(),
            name: "Corp Mirror".to_string(),
            enabled: true,
            mode: crate::network::mirror::MirrorRuleMode::PrefixWrap,
            match_patterns: vec!["github.com".to_string()],
            target: "https://corp.example.com/".to_string(),
            priority: 5,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        };
        profile.mirror_rules.push(custom.clone());

        let mut catalog_mirrors = UrlMirrorRule::builtin_github_mirrors();
        catalog_mirrors[0].target = "https://edge-fast.gh-proxy.org/".to_string();
        let catalog = SignedMirrorCatalog {
            schema_version: crate::network::remote_mirrors::SIGNED_MIRRORS_SCHEMA_VERSION,
            revision: 3,
            published_at: "2026-12-13T12:00:00Z".to_string(),
            mirrors: catalog_mirrors,
            signature_ed25519: "00".repeat(64),
        };

        let applied = profile.apply_signed_mirror_catalog(&catalog).unwrap();
        assert_eq!(applied, catalog.mirrors.len());
        assert_eq!(profile.remote_mirrors_revision, 3);
        // 保留自定义规则
        assert!(profile.mirror_rules.iter().any(|r| r.id == custom.id));
        // 保留用户对同 ID 内置规则的显式禁用偏好
        let disabled_rule = profile
            .mirror_rules
            .iter()
            .find(|r| r.id == disabled_id)
            .unwrap();
        assert!(!disabled_rule.enabled);
        assert_eq!(disabled_rule.target, "https://edge-fast.gh-proxy.org/");

        // 同修订号或更低修订号必须触发防回滚拒绝
        assert!(profile.apply_signed_mirror_catalog(&catalog).is_err());
        let mut older = catalog.clone();
        older.revision = 2;
        assert!(profile.apply_signed_mirror_catalog(&older).is_err());
    }

    #[test]
    fn profile_validate_rejects_invalid_enabled_mirror_rules_and_allows_disabled_skeletons() {
        // 1. 已禁用的空白骨架规则允许保存
        let mut skeleton_profile = SharedNetworkProfile::default();
        skeleton_profile
            .mirror_rules
            .extend(UrlMirrorRule::common_source_skeletons());
        assert!(skeleton_profile.validate().is_ok());
        assert!(skeleton_profile.validate_mirror_rules().is_empty());

        // 2. 启用且目标为空的规则必须被拦截
        let mut empty_target_profile = SharedNetworkProfile::default();
        empty_target_profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("bad-empty"),
            name: String::from("Empty Target"),
            enabled: true,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("github.com")],
            target: String::new(),
            priority: 100,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        });
        let err = empty_target_profile.validate().unwrap_err();
        assert!(err.to_string().contains("bad-empty"));

        // 3. 非法 PathTemplate 占位符必须被拦截
        let mut bad_template_profile = SharedNetworkProfile::default();
        bad_template_profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("bad-tpl"),
            name: String::from("Bad Template"),
            enabled: true,
            mode: MirrorRuleMode::PathTemplate,
            match_patterns: vec![String::from("crates.io")],
            target: String::from("https://rsproxy.cn/{unknown_var}"),
            priority: 100,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        });
        let errs = bad_template_profile.validate_mirror_rules();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].0, "bad-tpl");
        assert!(bad_template_profile.validate().is_err());

        // 4. 合法 PathTemplate 规则完整支持 TOML / JSON 往返持久化
        let mut valid_tpl_profile = SharedNetworkProfile::default();
        valid_tpl_profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("crates-tpl"),
            name: String::from("Crates Template"),
            enabled: true,
            mode: MirrorRuleMode::PathTemplate,
            match_patterns: vec![String::from("crates.io")],
            target: String::from("https://rsproxy.cn{path}?{query}"),
            priority: 90,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        });
        let toml_text = valid_tpl_profile.to_toml_persisted().unwrap();
        let reparsed = SharedNetworkProfile::from_toml_str(&toml_text).unwrap();
        let found = reparsed
            .mirror_rules
            .iter()
            .find(|r| r.id == "crates-tpl")
            .unwrap();
        assert_eq!(found.mode, MirrorRuleMode::PathTemplate);
        assert_eq!(found.target, "https://rsproxy.cn{path}?{query}");
    }

    #[test]
    fn migrate_if_needed_supplements_api_github_host_for_existing_builtins_without_touching_custom_rules()
     {
        let mut profile = SharedNetworkProfile::default();
        // 模拟存量 v4 档案：内置 GitHub 镜像尚未包含 `api.github.com`，且包含一条禁用内置规则与一条自定义规则
        for rule in &mut profile.mirror_rules {
            rule.match_patterns
                .retain(|pattern| !pattern.eq_ignore_ascii_case("api.github.com"));
        }
        if let Some(first_builtin) = profile
            .mirror_rules
            .iter_mut()
            .find(|r| r.is_builtin_github_mirror())
        {
            first_builtin.enabled = false;
        }
        profile.mirror_rules.push(UrlMirrorRule {
            id: String::from("custom-gh-only"),
            name: String::from("Custom GH Only"),
            enabled: true,
            mode: MirrorRuleMode::PrefixWrap,
            match_patterns: vec![String::from("github.com")],
            target: String::from("https://mirror.example.com/"),
            priority: 1,
            bypass_proxy: true,
            fallback_to_origin: true,
            last_latency_ms: None,
            builtin: false,
        });

        assert!(
            profile.migrate_if_needed(),
            "missing api.github.com on built-in rules should trigger idempotent migration"
        );
        // 内置规则均应补齐 api.github.com，且用户禁用状态保持不变
        let mut saw_disabled = false;
        for rule in profile
            .mirror_rules
            .iter()
            .filter(|r| r.is_builtin_github_mirror())
        {
            assert!(
                rule.match_patterns
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case("api.github.com")),
                "built-in rule {} should include api.github.com after migration",
                rule.id
            );
            if !rule.enabled {
                saw_disabled = true;
            }
        }
        assert!(saw_disabled, "user disabled state must be preserved");

        // 自定义规则不得被改写
        let custom = profile
            .mirror_rules
            .iter()
            .find(|r| r.id == "custom-gh-only")
            .unwrap();
        assert_eq!(custom.match_patterns, vec![String::from("github.com")]);

        // 二次调用必须幂等返回 false
        assert!(!profile.migrate_if_needed());
    }

    #[test]
    fn oversized_toml_json_and_disk_profile_are_rejected_before_parsing() {
        let oversized = "a".repeat(MAX_NETWORK_PROFILE_BYTES + 1);
        assert!(
            SharedNetworkProfile::from_toml_str(&oversized)
                .unwrap_err()
                .to_string()
                .contains("exceeds max size")
        );
        assert!(
            SharedNetworkProfile::from_json_str(&oversized)
                .unwrap_err()
                .to_string()
                .contains("exceeds max size")
        );
        assert!(
            SharedNetworkProfile::import_from_str(&oversized)
                .unwrap_err()
                .to_string()
                .contains("exceeds max size")
        );

        let dir = unique_temp_dir("oversized-file");
        let shared = dir.join("network.toml");
        fs::write(&shared, oversized.as_bytes()).unwrap();
        let mut store = NetworkProfileStore::new(shared, None, NetworkProfileMode::InheritShared);
        let err = store
            .reload_if_changed()
            .expect_err("oversized profile file must be rejected");
        assert!(err.to_string().contains("exceeds max size"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_enforces_rule_counts_duplicate_ids_and_field_bounds() {
        // 1. 超过最大镜像规则数
        let mut too_many_rules = SharedNetworkProfile::default();
        too_many_rules.mirror_rules.clear();
        for idx in 0..=MAX_MIRROR_RULES {
            too_many_rules.mirror_rules.push(UrlMirrorRule {
                id: format!("custom-rule-{idx}"),
                name: format!("Custom Rule {idx}"),
                enabled: false,
                mode: MirrorRuleMode::PrefixWrap,
                match_patterns: vec![String::from("github.com")],
                target: String::new(),
                priority: 100,
                bypass_proxy: true,
                fallback_to_origin: true,
                last_latency_ms: None,
                builtin: false,
            });
        }
        assert!(
            too_many_rules
                .validate()
                .unwrap_err()
                .to_string()
                .contains("mirror_rules exceeds max entries")
        );

        // 2. 重复规则 ID 必须被拒绝
        let mut dup_profile = SharedNetworkProfile::default();
        let dup_rule = dup_profile.mirror_rules[0].clone();
        dup_profile.mirror_rules.push(dup_rule);
        assert!(
            dup_profile
                .validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate mirror rule id")
        );

        // 3. 空 ID 与控制字符字段必须被拒绝
        let mut empty_id = SharedNetworkProfile::default();
        empty_id.mirror_rules[0].id = String::from("   ");
        assert!(empty_id.validate().is_err());

        let mut ctrl_name = SharedNetworkProfile::default();
        ctrl_name.mirror_rules[0].name = String::from("bad\nname");
        assert!(ctrl_name.validate().is_err());

        let mut ctrl_proxy_host = SharedNetworkProfile::default();
        ctrl_proxy_host.proxy.manual.host = String::from("127.0.0.1\r\n");
        assert!(ctrl_proxy_host.validate().is_err());

        // 4. no_proxy 数量超限必须被拒绝
        let mut too_many_no_proxy = SharedNetworkProfile::default();
        too_many_no_proxy.proxy.no_proxy =
            vec![String::from("example.com"); MAX_NO_PROXY_ENTRIES + 1];
        assert!(
            too_many_no_proxy
                .validate()
                .unwrap_err()
                .to_string()
                .contains("no_proxy exceeds max entries")
        );

        // 5. match_patterns 数量超限必须被拒绝
        let mut too_many_patterns = SharedNetworkProfile::default();
        too_many_patterns.mirror_rules[0].match_patterns =
            vec![String::from("github.com"); MAX_MIRROR_RULE_MATCH_PATTERNS + 1];
        assert!(
            too_many_patterns
                .validate()
                .unwrap_err()
                .to_string()
                .contains("match_patterns exceeds max entries")
        );
    }

    #[cfg(unix)]
    #[test]
    fn reload_and_atomic_write_refuse_to_follow_symlinks() {
        let dir = unique_temp_dir("no-symlink");
        let real_file = dir.join("real-network.toml");
        let link_file = dir.join("link-network.toml");

        let profile = SharedNetworkProfile::default();
        let toml_text = profile.to_toml_persisted().unwrap();
        fs::write(&real_file, toml_text.as_bytes()).unwrap();
        std::os::unix::fs::symlink(&real_file, &link_file).unwrap();

        let mut store =
            NetworkProfileStore::new(link_file.clone(), None, NetworkProfileMode::InheritShared);
        let load_err = store
            .reload_if_changed()
            .expect_err("reload_if_changed must refuse symlink");
        assert!(load_err.to_string().contains("symlink"));

        let save_err = store
            .save_active(&profile)
            .expect_err("save_active must refuse symlink");
        assert!(save_err.to_string().contains("symlink"));

        let write_err = write_file_atomic_private(&link_file, b"hello")
            .expect_err("write_file_atomic_private must refuse symlink");
        assert!(write_err.to_string().contains("symlink"));

        // 确认符号链接指向的真实文件未被篡改
        assert_eq!(fs::read_to_string(&real_file).unwrap(), toml_text);

        let _ = fs::remove_dir_all(&dir);
    }
}
