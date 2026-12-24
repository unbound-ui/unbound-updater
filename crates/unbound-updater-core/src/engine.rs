//! 端到端自更新编排引擎（[`UpdaterEngine`]）。
//!
//! 将版本检查、发布源下载、`SHA256SUMS.txt` 完整性校验、归档解压、四种安装布局替换、
//! 中途失败自动回滚与历史 `.old` 备份清理收敛为统一、可离线验证的状态流。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::archive::{ArchiveExtractor, SystemArchiveExtractor};
use crate::checksum::{CHECKSUM_MANIFEST_NAME, ChecksumVerifier};
use crate::error::{UpdateError, UpdateResult};
use crate::layout::{
    ExternalUpdaterHandoff, InstallLayout, SwapEntry, SwapKind, apply_swaps_transactionally,
    cleanup_old_backups, cleanup_rollback_backups, locate_extracted_dir, locate_extracted_file,
};
use crate::source::{GitHubReleaseSource, ReleaseMetadata, ReleaseSource};
use crate::version::{SemVer, VersionPolicy};

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// 端到端更新执行配置。
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    /// 目标仓库标识（如 `pengjiaxusz/pengj-env`）。
    pub repo: String,
    /// 当前已安装版本号（如 `0.2.0` 或 `v0.2.0`）。
    pub current_version: String,
    /// 可选显式目标版本或 Tag；为空时按 [`VersionPolicy`] 自动发现最新版本。
    pub target_version: Option<String>,
    /// 目标平台发布资产文件名（如 `pengj-env-linux-x86_64.tar.gz`）。
    pub asset_name: String,
    /// 校验清单文件名（默认为 `SHA256SUMS.txt`）。
    pub checksum_manifest_name: String,
    /// 是否强制执行 `SHA256SUMS.txt` 完整性校验（生产环境强烈建议保持 `true`）。
    pub verify_checksum: bool,
    /// 版本通道、降级与重装策略。
    pub policy: VersionPolicy,
    /// 演习模式：仅检查版本并返回计划，不下载资产也不修改磁盘。
    pub dry_run: bool,
    /// 是否在更新前自动清理历史 `.old` / `.old-*` 残留备份文件。
    pub cleanup_old_files: bool,
    /// 安装布局策略。
    pub layout: InstallLayout,
}

impl UpdateConfig {
    /// 以安全默认值构造 [`UpdateConfig`]（默认启用 SHA-256 校验、稳定版通道与旧备份清理）。
    #[must_use]
    pub fn new(
        repo: impl Into<String>,
        current_version: impl Into<String>,
        asset_name: impl Into<String>,
        layout: InstallLayout,
    ) -> Self {
        Self {
            repo: repo.into(),
            current_version: current_version.into(),
            target_version: None,
            asset_name: asset_name.into(),
            checksum_manifest_name: String::from(CHECKSUM_MANIFEST_NAME),
            verify_checksum: true,
            policy: VersionPolicy::stable(),
            dry_run: false,
            cleanup_old_files: true,
            layout,
        }
    }
}

/// 版本检查返回报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckReport {
    /// 当前已安装版本号（不含前导 `v`）。
    pub current: String,
    /// 远端选出的目标版本号（不含前导 `v`）。
    pub latest: String,
    /// 远端选出的完整 Tag（含前导 `v`）。
    pub latest_tag: String,
    /// 远端选出版本是否为预发布版本。
    pub prerelease: bool,
    /// 按给定 [`VersionPolicy`] 判定是否需要更新。
    pub update_available: bool,
    /// 发布详情页 URL。
    pub release_url: String,
}

/// 端到端自更新执行报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    /// 更新前版本号。
    pub current_version: String,
    /// 目标发布 Tag。
    pub target_tag: String,
    /// 目标版本号。
    pub target_version: String,
    /// 使用的发布资产文件名。
    pub asset_name: String,
    /// 校验通过的 SHA-256 小写十六进制摘要（演习、跳过或关闭校验时为 `None`）。
    pub sha256: Option<String>,
    /// 本次原子替换落盘的目标路径列表。
    pub replaced_paths: Vec<PathBuf>,
    /// 本次顺手清理的历史 `.old` 备份数量。
    pub cleaned_backups: usize,
    /// 若当前版本已满足策略无需更新，则为 `true`。
    pub skipped_up_to_date: bool,
    /// 是否处于演习模式。
    pub dry_run: bool,
    /// 当采用 [`InstallLayout::ExternalUpdater`] 布局时返回的外部更新器移交契约。
    pub external_handoff: Option<ExternalUpdaterHandoff>,
}

/// 通用跨平台自更新编排引擎。
#[derive(Debug, Clone)]
pub struct UpdaterEngine<S, E> {
    source: S,
    extractor: E,
}

impl UpdaterEngine<GitHubReleaseSource, SystemArchiveExtractor> {
    /// 构造默认生产实例（系统 `curl` GitHub 发布源 + 系统归档解压器）。
    #[must_use]
    pub fn with_default_system() -> Self {
        Self {
            source: GitHubReleaseSource::default(),
            extractor: SystemArchiveExtractor,
        }
    }
}

impl<S: ReleaseSource, E: ArchiveExtractor> UpdaterEngine<S, E> {
    /// 使用自定义发布源与归档解压器构造更新引擎。
    #[must_use]
    pub fn new(source: S, extractor: E) -> Self {
        Self { source, extractor }
    }

    /// 仅检查远端是否存在符合 [`VersionPolicy`] 的可更新版本，不修改本地文件系统。
    pub fn check(
        &self,
        repo: &str,
        current_version: &str,
        policy: &VersionPolicy,
    ) -> UpdateResult<UpdateCheckReport> {
        let current = SemVer::parse(current_version)?;
        let latest = self.source.fetch_latest_release(repo, policy)?;
        let update_available = policy.should_update(&current, &latest.version);
        Ok(UpdateCheckReport {
            current: current.to_version_string(),
            latest: latest.version.to_version_string(),
            latest_tag: latest.tag,
            prerelease: latest.prerelease,
            update_available,
            release_url: latest.release_url,
        })
    }

    /// 按通道策略与必需资产清单查找高于当前版本（或满足策略）且资产已就绪的最高发布版本。
    ///
    /// 若最新发布的当前平台资产尚未上传，会自动跳过并继续检查更早版本；
    /// 若无任何资产就绪且满足升级条件的版本，静默返回 `Ok(None)`（绝不报错）。
    pub fn find_ready_release(
        &self,
        repo: &str,
        current_version: &str,
        policy: &VersionPolicy,
        required_assets: &[&str],
    ) -> UpdateResult<Option<ReleaseMetadata>> {
        let current = SemVer::parse(current_version)?;
        let Some(latest) = self
            .source
            .fetch_latest_ready_release(repo, policy, required_assets)?
        else {
            return Ok(None);
        };
        if policy.should_update(&current, &latest.version) {
            Ok(Some(latest))
        } else {
            Ok(None)
        }
    }

    /// 检查远端是否存在符合 [`VersionPolicy`] 且全部 `required_assets` 均真实存在的可更新版本。
    ///
    /// 当最新版本仍在编译、目标平台资产尚未上传且不存在其他更高已就绪版本时，
    /// 静默返回 `update_available: false`（绝不报错）。
    pub fn check_with_required_assets(
        &self,
        repo: &str,
        current_version: &str,
        policy: &VersionPolicy,
        required_assets: &[&str],
    ) -> UpdateResult<UpdateCheckReport> {
        let current = SemVer::parse(current_version)?;
        let Some(latest) = self
            .source
            .fetch_latest_ready_release(repo, policy, required_assets)?
        else {
            return Ok(UpdateCheckReport {
                current: current.to_version_string(),
                latest: current.to_version_string(),
                latest_tag: current.to_tag(),
                prerelease: current.is_prerelease(),
                update_available: false,
                release_url: String::new(),
            });
        };
        let update_available = policy.should_update(&current, &latest.version);
        Ok(UpdateCheckReport {
            current: current.to_version_string(),
            latest: latest.version.to_version_string(),
            latest_tag: latest.tag,
            prerelease: latest.prerelease,
            update_available,
            release_url: latest.release_url,
        })
    }

    /// 执行完整的自更新流程：版本解析 -> 校验下载 -> 解压预检 -> 事务原子替换（失败自动回滚）-> 清理暂存。
    pub fn update(&self, config: &UpdateConfig) -> UpdateResult<UpdateReport> {
        let current = SemVer::parse(&config.current_version)?;
        let cleaned_backups = if config.cleanup_old_files && !config.dry_run {
            cleanup_layout_backups(&config.layout)
        } else {
            0
        };

        let release = match &config.target_version {
            Some(raw_tag) => self.source.fetch_release_by_tag(&config.repo, raw_tag)?,
            None => self
                .source
                .fetch_latest_release(&config.repo, &config.policy)?,
        };

        if !config.policy.should_update(&current, &release.version) {
            return Ok(UpdateReport {
                current_version: current.to_version_string(),
                target_tag: release.tag,
                target_version: release.version.to_version_string(),
                asset_name: config.asset_name.clone(),
                sha256: None,
                replaced_paths: Vec::new(),
                cleaned_backups,
                skipped_up_to_date: true,
                dry_run: config.dry_run,
                external_handoff: None,
            });
        }

        if config.dry_run {
            return Ok(UpdateReport {
                current_version: current.to_version_string(),
                target_tag: release.tag,
                target_version: release.version.to_version_string(),
                asset_name: config.asset_name.clone(),
                sha256: None,
                replaced_paths: planned_target_paths(&config.layout),
                cleaned_backups,
                skipped_up_to_date: false,
                dry_run: true,
                external_handoff: None,
            });
        }

        let asset_url = release.asset_url(&config.asset_name);
        let verified_sha256 = if config.verify_checksum {
            let sums_url = release.asset_url(&config.checksum_manifest_name);
            let sums_bytes = self.source.download_bytes(&sums_url)?;
            let sums_text = String::from_utf8_lossy(&sums_bytes);
            let asset_bytes = self.source.download_bytes(&asset_url)?;
            let digest = ChecksumVerifier::verify_against_manifest(
                &config.asset_name,
                &asset_bytes,
                &sums_text,
            )?;
            (Some(digest), asset_bytes)
        } else {
            let asset_bytes = self.source.download_bytes(&asset_url)?;
            (None, asset_bytes)
        };
        let (sha256, asset_bytes) = verified_sha256;

        match &config.layout {
            InstallLayout::ExternalUpdater(spec) => {
                let staging_dir = spec
                    .staging_dir
                    .clone()
                    .unwrap_or_else(|| spec.target_dir.join(".pengj-updater-handoff"));
                fs::create_dir_all(&staging_dir)?;
                let package_path = staging_dir.join(&config.asset_name);
                fs::write(&package_path, &asset_bytes)?;

                let expected_hash = sha256
                    .clone()
                    .unwrap_or_else(|| ChecksumVerifier::compute_hex(&asset_bytes));
                let args = ExternalUpdaterHandoff::build_spawn_args(
                    spec.wait_pid,
                    &package_path,
                    &spec.target_dir,
                    &spec.relaunch_exe,
                    &expected_hash,
                    &spec.extra_args,
                );
                let handoff = ExternalUpdaterHandoff {
                    updater_binary: spec.updater_binary.clone(),
                    package_path,
                    target_dir: spec.target_dir.clone(),
                    relaunch_exe: spec.relaunch_exe.clone(),
                    expected_sha256: expected_hash,
                    args,
                };
                Ok(UpdateReport {
                    current_version: current.to_version_string(),
                    target_tag: release.tag,
                    target_version: release.version.to_version_string(),
                    asset_name: config.asset_name.clone(),
                    sha256,
                    replaced_paths: Vec::new(),
                    cleaned_backups,
                    skipped_up_to_date: false,
                    dry_run: false,
                    external_handoff: Some(handoff),
                })
            }
            _ => {
                let staging_parent = layout_staging_parent(&config.layout);
                fs::create_dir_all(&staging_parent)?;
                let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
                let staging_dir = staging_parent
                    .join(format!(".pengj-updater-stage-{}-{seq}", std::process::id()));
                if staging_dir.exists() {
                    let _ = fs::remove_dir_all(&staging_dir);
                }
                fs::create_dir_all(&staging_dir)?;

                let outcome = self.stage_and_apply_layout(
                    &config.layout,
                    &config.asset_name,
                    &asset_bytes,
                    &staging_dir,
                );
                let _ = fs::remove_dir_all(&staging_dir);
                let replaced_paths = outcome?;

                Ok(UpdateReport {
                    current_version: current.to_version_string(),
                    target_tag: release.tag,
                    target_version: release.version.to_version_string(),
                    asset_name: config.asset_name.clone(),
                    sha256,
                    replaced_paths,
                    cleaned_backups,
                    skipped_up_to_date: false,
                    dry_run: false,
                    external_handoff: None,
                })
            }
        }
    }

    fn stage_and_apply_layout(
        &self,
        layout: &InstallLayout,
        asset_name: &str,
        asset_bytes: &[u8],
        staging_dir: &Path,
    ) -> UpdateResult<Vec<PathBuf>> {
        let downloaded_path = staging_dir.join(asset_name);
        fs::write(&downloaded_path, asset_bytes)?;

        let swaps = match layout {
            InstallLayout::SingleBinary {
                install_dir,
                binary_name,
                bundle_subdir,
                raw_binary_asset,
            } => {
                let staged_bin = if *raw_binary_asset {
                    downloaded_path
                } else {
                    let extract_dir = staging_dir.join("extracted");
                    self.extractor.extract(&downloaded_path, &extract_dir)?;
                    locate_extracted_file(&extract_dir, bundle_subdir.as_deref(), binary_name)
                        .ok_or_else(|| UpdateError::MissingArtifact(binary_name.clone()))?
                };
                vec![SwapEntry {
                    staged: staged_bin,
                    dest: install_dir.join(binary_name),
                    kind: SwapKind::Executable,
                }]
            }
            InstallLayout::DualBinary {
                install_dir,
                primary_binary,
                secondary_binary,
                bundle_subdir,
            } => {
                let extract_dir = staging_dir.join("extracted");
                self.extractor.extract(&downloaded_path, &extract_dir)?;
                // 预检双二进制均存在，避免替换第一个后才发现缺失第二个
                let staged_primary =
                    locate_extracted_file(&extract_dir, bundle_subdir.as_deref(), primary_binary)
                        .ok_or_else(|| UpdateError::MissingArtifact(primary_binary.clone()))?;
                let staged_secondary =
                    locate_extracted_file(&extract_dir, bundle_subdir.as_deref(), secondary_binary)
                        .ok_or_else(|| UpdateError::MissingArtifact(secondary_binary.clone()))?;
                vec![
                    SwapEntry {
                        staged: staged_primary,
                        dest: install_dir.join(primary_binary),
                        kind: SwapKind::Executable,
                    },
                    SwapEntry {
                        staged: staged_secondary,
                        dest: install_dir.join(secondary_binary),
                        kind: SwapKind::Executable,
                    },
                ]
            }
            InstallLayout::BinaryWithAssets {
                install_root,
                binary_rel_path,
                binary_name,
                assets_dir_name,
                bundle_subdir,
            } => {
                let extract_dir = staging_dir.join("extracted");
                self.extractor.extract(&downloaded_path, &extract_dir)?;
                let staged_bin =
                    locate_extracted_file(&extract_dir, bundle_subdir.as_deref(), binary_name)
                        .ok_or_else(|| UpdateError::MissingArtifact(binary_name.clone()))?;
                let staged_assets =
                    locate_extracted_dir(&extract_dir, bundle_subdir.as_deref(), assets_dir_name)
                        .ok_or_else(|| UpdateError::MissingArtifact(assets_dir_name.clone()))?;
                vec![
                    SwapEntry {
                        staged: staged_bin,
                        dest: install_root.join(binary_rel_path),
                        kind: SwapKind::Executable,
                    },
                    SwapEntry {
                        staged: staged_assets,
                        dest: install_root.join(assets_dir_name),
                        kind: SwapKind::Directory,
                    },
                ]
            }
            InstallLayout::ExternalUpdater(_) => {
                return Err(UpdateError::ExternalUpdater(String::from(
                    "external updater layout must be handled via external staging path",
                )));
            }
        };

        apply_swaps_transactionally(&swaps)
    }
}

fn layout_staging_parent(layout: &InstallLayout) -> PathBuf {
    match layout {
        InstallLayout::SingleBinary { install_dir, .. }
        | InstallLayout::DualBinary { install_dir, .. } => install_dir.clone(),
        InstallLayout::BinaryWithAssets { install_root, .. } => install_root.clone(),
        InstallLayout::ExternalUpdater(spec) => spec.target_dir.clone(),
    }
}

fn planned_target_paths(layout: &InstallLayout) -> Vec<PathBuf> {
    match layout {
        InstallLayout::SingleBinary {
            install_dir,
            binary_name,
            ..
        } => vec![install_dir.join(binary_name)],
        InstallLayout::DualBinary {
            install_dir,
            primary_binary,
            secondary_binary,
            ..
        } => vec![
            install_dir.join(primary_binary),
            install_dir.join(secondary_binary),
        ],
        InstallLayout::BinaryWithAssets {
            install_root,
            binary_rel_path,
            assets_dir_name,
            ..
        } => vec![
            install_root.join(binary_rel_path),
            install_root.join(assets_dir_name),
        ],
        InstallLayout::ExternalUpdater(spec) => vec![spec.target_dir.clone()],
    }
}

fn cleanup_layout_backups(layout: &InstallLayout) -> usize {
    match layout {
        InstallLayout::SingleBinary {
            install_dir,
            binary_name,
            ..
        } => cleanup_old_backups(install_dir, binary_name) + cleanup_rollback_backups(install_dir),
        InstallLayout::DualBinary {
            install_dir,
            primary_binary,
            secondary_binary,
            ..
        } => {
            cleanup_old_backups(install_dir, primary_binary)
                + cleanup_old_backups(install_dir, secondary_binary)
                + cleanup_rollback_backups(install_dir)
        }
        InstallLayout::BinaryWithAssets {
            install_root,
            binary_rel_path,
            assets_dir_name,
            ..
        } => {
            let bin_path = install_root.join(binary_rel_path);
            let bin_cleaned = match (
                bin_path.parent(),
                bin_path.file_name().and_then(|n| n.to_str()),
            ) {
                (Some(parent), Some(name)) => cleanup_old_backups(parent, name),
                _ => 0,
            };
            let assets_cleaned = cleanup_old_backups(install_root, assets_dir_name);
            bin_cleaned + assets_cleaned + cleanup_rollback_backups(install_root)
        }
        InstallLayout::ExternalUpdater(_) => 0,
    }
}
