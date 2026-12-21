---
id: 2026-12-21-verified-manifest-cache-fast-resume
kind: new-system
crates:
  - unbound-updater
adrs: []
summary: 新增有界、固定 TTL 的进程内已验签清单内存缓存（DEFAULT_MANIFEST_CACHE_TTL = 15 分钟、容量上限 8 条按验签完成时间淘汰、命中不续命、键绑定完整发现上下文并按 Arc::ptr_eq 校验验签器实例身份）；UpdateCoordinator 新增 with_manifest_cache_ttl(self, ttl: Duration) -> Self（Duration::ZERO 禁用）与 invalidate_manifest_cache(&self)；暂存入口在抢占单槽前只读 peek 缓存，命中时直接进入 Downloading 跳过 Checking 上报与发现/清单拉取，仅缓存命中路径遇资产 HTTP 404 时最多失效并回退一次完整发现与验签；安全/完整性错误严格 Fail-Closed 并失效同键缓存。保持 UpdateCoordinator::new、UpdateCheckSummary 与 ArtifactFetcher 签名零破坏向后兼容。
verification:
  - cargo check --workspace --all-targets
  - cargo nextest run -p unbound-updater --no-fail-fast
  - 确认宿主应用与上层 UI 桥接层在更新渠道切换分支（旧渠道 != 新渠道）显式调用 coordinator.invalidate_manifest_cache()，杜绝往返切换命中旧渠道缓存。
  - 确认未对 UpdateCoordinator::new、UpdateCheckSummary 与 ArtifactFetcher 产生任何破坏性适配需求。
---

## 变更摘要

1. **新增公开常量与协调器方法（`new-system`，零破坏向后兼容）**：
   - `unbound_updater::DEFAULT_MANIFEST_CACHE_TTL: Duration = Duration::from_secs(15 * 60)`（15 分钟固定 TTL，命中不续命）。
   - `UpdateCoordinator::with_manifest_cache_ttl(self, ttl: Duration) -> Self`（传 `Duration::ZERO` 表示禁用缓存）。
   - `UpdateCoordinator::invalidate_manifest_cache(&self)`（显式清空协调器内的已验签清单内存缓存）。
   - `UpdateCoordinator::new`、`UpdateCheckSummary` 与 `ArtifactFetcher` trait 签名保持完全不变。

2. **内部行为与安全不变量**：
   - **有界容量与固定 TTL**：内部维护 `VerifiedManifestCache`（容量上限 `8` 条，超出时按 `verified_at` 淘汰最旧条目），以远端清单拉取并验签成功的单调时钟时刻为准，命中不续命。
   - **缓存键与验签器身份**：键绑定 `(channel, current_version, target_platform, github_repo, asset_base_url, manifest_url_override, channel_index_urls, discovery_high_water_path)`；条目持有 `Option<Arc<dyn ManifestSignatureVerifier + Send + Sync>>`，命中校验使用 `Arc::ptr_eq`（双 `None` 相等，仅一侧 `Some` 不等）。
   - **写入与失效时机**：仅在远端验签成功且确有可用更新时写入（`check_incremental_update` 中 `update_available == true` 或 `stage_incremental_update*` 远端验签成功）；`UpToDate`、HTTP 404 与安全/完整性错误一律不写入，且遇安全/完整性错误时必失效同键缓存并严格 Fail-Closed（禁回退至未签名整包）。
   - **抢占单槽前只读 peek 与跳过 `Checking`**：`stage_incremental_update_with_extractor` 在 `try_acquire_slot` 前加锁只读 peek 缓存；命中则直接以 `CoordinatorPhase::Downloading { job_id, target_version }` 抢占单槽，跳过 `UpdateProgressPhase::Checking` 上报、多源发现与清单拉取，直奔 `stage_from_manifest` 断点续传。
   - **资产 404 单次回退**：仅缓存命中路径在 `stage_from_manifest` 返回 `err.is_not_found()`（HTTP 404）时触发最多 1 次回退：失效该键缓存 → 切换相位至 `CoordinatorPhase::Checking { job_id }` 并上报 `Checking` → 重跑一次完整发现与验签清单；非缓存路径遇资产 404 不触发二次发现。

## 迁移步骤

1. **渠道切换显式失效（推荐）**：
   - 宿主应用或上层 UI 桥接层在切换更新渠道（`prev_channel != new_channel`）时，调用 `coordinator.invalidate_manifest_cache()`，避免 `A -> B -> A` 往返切换在 TTL 内误命中旧状态。
2. **自定义 TTL 或禁用缓存（可选）**：
   - 如需缩短固定 TTL 或在确定性测试中禁用缓存，可使用链式构造 `UpdateCoordinator::new(reporter).with_manifest_cache_ttl(ttl)`（传 `Duration::ZERO` 禁用）。
3. **恢复下载入口（无需改动）**：
   - 既有的 `stage_incremental_update` / `stage_incremental_update_with_extractor` 调用方无需修改签名即可自动获得命中跳过发现与 `Checking` 的快速路径。

## 验证要点

- 远程路由执行 `cargo check --workspace --all-targets` 与 `cargo nextest run -p unbound-updater --no-fail-fast`。
- 校验 `docs/migrations/` 账本格式：`node .agents/skills/dependency-migrate/scripts/migration-ledger.mjs lint --dir docs/migrations`。
