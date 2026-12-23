---
id: 2026-12-23-concurrent-mirror-discovery-race
kind: breaking
crates:
  - unbound-updater
adrs: []
summary: MirrorRequestOptions 新增公开字段 race_candidates（默认 false，discovery_read_only 默认 true）与 with_race_candidates 构建器；内置 GitHub 镜像白名单及存量档案自动迁移纳入 api.github.com；GitHub Releases API 发现启用镜像与并发竞速；Stable 通道同步放通无签名构建的 latest manifest 发现并与 GitHub API 并发竞速，任一途径先返回即刻成功。
verification:
  - cargo check --workspace --all-targets
  - cargo clippy --workspace --all-targets -- -D warnings
  - cargo nextest run --workspace --no-fail-fast
  - 确认下游构造 MirrorRequestOptions 字面量时已补充 race_candidates 字段（推荐使用 MirrorRequestOptions::default() 或 builder）。
  - 确认下游内置 GitHub 镜像预设主机列表（如有独立副本）同步包含 api.github.com。
---

## 变更摘要

1. **公开结构体扩展（`breaking`）**：
   - `MirrorRequestOptions` 新增公开字段 `pub race_candidates: bool`（`Default` 与 `public_read_only()` 为 `false`，`discovery_read_only(...)` 默认为 `true`），并新增构建器方法 `with_race_candidates(bool)`。
   - 当 `race_candidates == true` 时，`MirrorHttpClient::get_bytes` 将启用有界并发波次竞速（单波最多 4 路，首波固定包含最优镜像候选与 `origin` 正面竞速），任一候选率先返回 `2xx`/`304` 立即胜出并取消同波较慢候选。

2. **多途径与镜像池并发更新检查（`new-system`）**：
   - `UrlMirrorRule::builtin_github_mirrors()` 匹配主机白名单新增 `"api.github.com"`，`SharedNetworkProfile::migrate_if_needed()` 会为存量档案中的内置 GitHub 镜像规则幂等补齐 `"api.github.com"`（不改写用户自定义规则与禁用状态）。
   - `discover_github_release_from_api_url` 启用 `allow_mirror = true` 与 `race_candidates = true`（严格保持只读鉴权剥离、JSON 防劫持校验与 `DirectOnly` 尊重）。
   - `discover_release_multi_source_with_cache` 对 `Stable` 通道解除无签名构建对 `LatestPlatformManifest` 的前置门禁（若调用方传入 `signature_verifier`，仍严格 Fail-Closed 验签），并与 `GitHubReleasesApi` 并发竞速，任一途径率先返回有效版本即刻完成。

## 迁移步骤

1. **适配 `MirrorRequestOptions` 字面量构造**：
   - 若下游存在显式结构体字面量构造 `MirrorRequestOptions { ... }`，请补充 `race_candidates: false` 或改用 `MirrorRequestOptions::default()` / `MirrorRequestOptions::discovery_read_only(...)`。
2. **同步下游独立镜像预设（可选）**：
   - 若宿主在设置页或配置模板中维护了独立的内置 GitHub 镜像主机白名单副本（如 `unbound-settings`），建议补充 `"api.github.com"` 以与 `unbound-updater` 内置规则保持一致。

## 验证要点

- 运行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo nextest run --workspace --no-fail-fast`。
- 校验 `docs/migrations/` Frontmatter 与命名规范。
