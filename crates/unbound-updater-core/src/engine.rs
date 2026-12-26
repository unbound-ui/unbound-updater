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

#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub repo: String,
    pub current_version: String,
    pub target_version: Option<String>,
    pub asset_name: String,
    pub checksum_manifest_name: String,
    pub verify_checksum: bool,
    pub policy: VersionPolicy,
    pub dry_run: bool,
    pub cleanup_old_files: bool,
    pub layout: InstallLayout,
}

impl UpdateConfig {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckReport {
    pub current: String,
    pub latest: String,
    pub latest_tag: String,
    pub prerelease: bool,
    pub update_available: bool,
    pub release_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    pub current_version: String,
    pub target_tag: String,
    pub target_version: String,
    pub asset_name: String,
    pub sha256: Option<String>,
    pub replaced_paths: Vec<PathBuf>,
    pub cleaned_backups: usize,
    pub skipped_up_to_date: bool,
    pub dry_run: bool,
    pub external_handoff: Option<ExternalUpdaterHandoff>,
}

#[derive(Debug, Clone)]
pub struct UpdaterEngine<S, E> {
    source: S,
    extractor: E,
}

impl UpdaterEngine<GitHubReleaseSource, SystemArchiveExtractor> {
    #[must_use]
    pub fn with_default_system() -> Self {
        Self {
            source: GitHubReleaseSource::default(),
            extractor: SystemArchiveExtractor,
        }
    }
}

impl<S: ReleaseSource, E: ArchiveExtractor> UpdaterEngine<S, E> {
    #[must_use]
    pub fn new(source: S, extractor: E) -> Self {
        Self { source, extractor }
    }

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
