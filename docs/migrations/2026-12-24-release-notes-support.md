---
id: 2026-12-24-release-notes-support
kind: breaking
crates:
  - unbound-updater-core
  - unbound-updater
  - unbound-updater-cli
adrs: []
summary: 为 UpdateManifest、PackManifestOptions、ReleaseMetadata、DiscoveredRelease 与 UpdateCheckSummary 新增可选向后兼容的 release_notes 字段（上限 64 KiB），pack-manifest CLI 新增 --release-notes / --release-notes-file 参数，更新预检优先返回清单内 release_notes 并缺省回退 GitHub Release body。
verification:
  - cargo fmt --all -- --check
  - cargo clippy --workspace --all-targets -- -D warnings
  - cargo test --workspace
---

## 变更摘要

1. **`unbound-updater-core`**：
   - `UpdateManifest` 与 `PackManifestOptions` 新增可选字段 `pub release_notes: Option<String>`（JSON 序列化/反序列化向后兼容，纯空白自动归一化为 `None`，校验长度上限 `MAX_RELEASE_NOTES_BYTES = 64 KiB`，纳入 `canonical_signing_bytes`）。
   - `ReleaseMetadata` 新增 `pub release_notes: Option<String>` 与 `with_release_notes` 构建器；`parse_github_releases_json` 自动解析并安全截断 GitHub Release 的 `body` 字段。
2. **`unbound-updater`**：
   - `DiscoveredRelease`、`PersistedReleaseMetadata` 与 `UpdateCheckSummary` 新增 `pub release_notes: Option<String>`。
   - `UpdateCoordinator::check_incremental_update` 优先透传清单中的 `release_notes`，缺省回退发现阶段提取的 GitHub Release `body`。
3. **`unbound-updater-cli`**：
   - `pack-manifest` 子命令新增 `--release-notes <TEXT>` 与 `--release-notes-file <PATH>` 可选参数。

## 迁移步骤

1. 下游若使用结构体字面量直接构造 `UpdateManifest`、`ReleaseMetadata`、`DiscoveredRelease` 或 `UpdateCheckSummary`，请补充 `release_notes: None`（`PackManifestOptions` 推荐使用 `..PackManifestOptions::default()`）。
2. 已有 `update-manifest*.json` 清单文件无需修改，缺失 `release_notes` 字段时默认反序列化为 `None`。
