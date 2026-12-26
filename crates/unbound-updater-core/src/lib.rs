pub mod archive;
pub mod channel_index;
pub mod checksum;
pub mod delta;
pub mod engine;
pub mod error;
pub mod external_updater;
mod json;
pub mod layout;
pub mod manifest;
pub mod source;
pub mod version;

pub use archive::{
    ArchiveExtractor, ArchiveFormat, MemoryArchiveExtractor, SystemArchiveExtractor,
    is_safe_relative_path, sanitize_relative_path, validate_extracted_tree,
};
pub use channel_index::{
    CHANNEL_INDEX_FILENAME, CHANNEL_INDEX_SCHEMA_VERSION, ChannelEntry, ChannelIndex,
    ChannelPlatformAsset, parse_and_verify_channel_index,
};
pub use checksum::{
    CHECKSUM_MANIFEST_NAME, ChecksumVerifier, Sha256Hasher, parse_sha256sums, sha256_file,
    sha256_file_and_len, sha256_hex, sha256_reader, verify_sha256,
};
pub use delta::{
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_PATCH_THRESHOLD, DELTA_ALGORITHM_V1, apply_delta,
    apply_delta_with_limit, compress_bytes, decompress_bytes, generate_delta,
    generate_delta_with_threshold,
};
pub use engine::{UpdateCheckReport, UpdateConfig, UpdateReport, UpdaterEngine};
pub use error::{UpdateError, UpdateResult};
pub use external_updater::{
    DEFAULT_LOCK_RETRY_COUNT, DEFAULT_LOCK_RETRY_INTERVAL_MS, DEFAULT_WAIT_TIMEOUT_MS,
    ExternalUpdateMode, ExternalUpdaterArgs, ExternalUpdaterOptions, ExternalUpdaterReport,
    ExternalUpdaterRuntime, STAGED_MANIFEST_SCHEMA_VERSION, StagedReplacementEntry,
    StagedTransactionManifest, SystemExternalUpdaterRuntime, UNBOUND_INSTALLER_RECEIPT_FILENAME,
    format_windows_command_line, launch_executable, parse_staged_manifest, sync_installer_receipt,
};
pub use layout::{
    AtomicTransactionResult, CROSS_DEVICE_STAGING_DIR_NAME, DEFAULT_TX_LOCK_RETRY_COUNT,
    DEFAULT_TX_LOCK_RETRY_INTERVAL_MS, ExternalUpdaterHandoff, ExternalUpdaterSpec,
    FALLBACK_ROLLBACK_DIR_NAME, FileReplacement, FileTransactionOptions, InstallLayout,
    PlatformTarget, apply_file_transaction, apply_file_transaction_with_options,
    cleanup_old_backups, cleanup_rollback_backups, cleanup_stale_backup_dirs,
};
pub use manifest::{
    ComponentSpec, DeltaApplyReport, DeltaPatch, FullPackage, MANIFEST_SCHEMA_VERSION,
    ManifestFile, ManifestSignatureVerifier, PackManifestOptions, PackManifestReport, PlanAction,
    PlanSummary, UpdateManifest, UpdatePlan, apply_manifest_update, current_utc_rfc3339,
    pack_manifest, plan_update, verify_manifest_assets,
};
pub use source::{
    GitHubReleaseSource, MemoryReleaseSource, ReleaseAsset, ReleaseMetadata, ReleaseSource,
    extract_tag_from_redirect_url, parse_github_releases_json,
};
pub use version::{ReleaseChannel, SemVer, VersionPolicy, normalize_tag};
