---
id: 2026-12-21-resilient-discovery-and-fail-closed
kind: breaking
crates:
  - unbound-updater-core
  - unbound-updater
adrs: []
summary: parse_github_releases_json 破坏性升级为返回 UpdateResult<Vec<ReleaseMetadata>>；Ed25519ManifestVerifier::from_configured_release_key() 破坏性升级为返回 UpdateResult<Option<Self>> 且在非 debug 构建缺钥/非法时 Fail-Closed；IncrementalUpdateRequest 新增 channel_index_urls 与 discovery_high_water_path；DiscoveredRelease 新增 source、index_sequence 与 manifest_sha256；ConnectivityCheckResult 新增 api_probe、mirror_probe 与 custom_discovery_probe 字段并新增 check_connectivity_layered 入口；引入签名静态通道索引（update-channels.json）、高水位防回放、404 精确语义、安全错误禁回退整包、运营方分散竞速与 SuspectedHijack / RateLimited 错误分类。
verification:
  - cargo check --workspace --all-targets
  - cargo nextest run --workspace --no-fail-fast
  - 确认所有下游 parse_github_releases_json 与 from_configured_release_key 调用点已显式处理 Result 错误。
  - 确认构造 IncrementalUpdateRequest 的下游代码已补充 channel_index_urls 与 discovery_high_water_path 字段。
  - 确认构造或匹配 ConnectivityCheckResult 的下游代码已补充 api_probe、mirror_probe 与 custom_discovery_probe 字段。
  - 确认发布构建（not(debug_assertions)）已注入合法 UNBOUND_RELEASE_ED25519_PUBLIC_KEY_HEX 或显式传入 allow_unsigned = true。
---

## 变更摘要

1. **破坏性 API 变更（`breaking`）**：
   - `unbound_updater_core::parse_github_releases_json(repo, raw)` 返回类型由 `Vec<ReleaseMetadata>` 改为 `UpdateResult<Vec<ReleaseMetadata>>`；HTML、空文本或非预期 JSON 错误对象显式返回错误，绝不静默返回空列表。
   - `Ed25519ManifestVerifier::from_configured_release_key()` 返回类型由 `Option<Self>` 改为 `UpdateResult<Option<Self>>`；在 `#[cfg(not(debug_assertions))]` 发布构建下，缺钥、空白、格式非法或命中 RFC 8032 全零测试钥一律 Fail-Closed 返回 `Err(UpdateError::Signature(_))`。新增显式豁免入口 `from_configured_release_key_with_policy(allow_unsigned)` 与可测辅助函数 `resolve_configured_release_key` / `resolve_configured_release_key_with_policy`。
   - `IncrementalUpdateRequest` 新增字段：
     - `pub channel_index_urls: Vec<String>`（宿主配置的自定义静态通道索引 URL 列表，走镜像池 + 直连）；
     - `pub discovery_high_water_path: Option<PathBuf>`（可选高水位线持久化文件路径，缺省落盘于 `updates_dir/discovery-high-water.json` 并按仓库标识隔离）。
   - `DiscoveredRelease` 新增字段：`pub source: DiscoverySource`、`pub index_sequence: Option<u64>`、`pub manifest_sha256: Option<String>`。
   - `ConnectivityCheckResult` 新增公开字段：`pub api_probe: Option<ConnectivityLayerProbe>`、`pub mirror_probe: Option<ConnectivityLayerProbe>`、`pub custom_discovery_probe: Option<ConnectivityLayerProbe>`（对下游结构体字面量构造或穷举匹配属于破坏性变更）。
   - 发现端点 HTTP 404 精确语义升级：`discover_github_release` / `discover_github_release_from_api_url` 在发现端点自身返回 HTTP 404 时显式返回 `Err`（`is_not_found() == true` 且 `is_network_related() == false`），不再静默转为 `Ok(None)`；仅当已确认版本存在但当前平台清单尚未就绪（发版窗口期）时静默返回 `Ok(None)`。
   - 安全与完整性错误禁回退：`stage_incremental_update*` 在清单拉取/校验遭遇 `Signature`、`ChecksumMismatch`、`MissingChecksum`、`UnsafePath`、`InvalidManifest`、`InvalidVersion`（含 SemVer 降级）、`SuspectedHijack` 或 `RedirectLoop` 时一律 Fail-Closed，严禁回退至未签名的 `FullPackageFallback`；仅清单返回 HTTP 404 且配置了兜底时允许回退。

2. **新增能力与弹性契约（`new-system`）**：
   - 统一单文件静态通道索引契约（`unbound-updater-core`）：`CHANNEL_INDEX_SCHEMA_VERSION = 1`、`CHANNEL_INDEX_FILENAME = "update-channels.json"`、`ChannelIndex`、`ChannelEntry`、`ChannelPlatformAsset`、`parse_and_verify_channel_index`。
   - 多途径发现仲裁与防冻结回放（`unbound-updater`）：`DiscoverySource`、`DiscoveryHighWaterStore`（按规范化 `repo` 隔离持久化并支持显式 `reset_repo` / `reset_all`）、`MultiSourceDiscoveryOptions`、`discover_release_multi_source`、`discover_release_multi_source_with_cache`。
     1. 并发查询 `channel_index_urls` 与仓库默认固定静态索引资产（`releases/download/channel-index/update-channels.json`），首条合法结果返回后在短聚合窗口内按最高 `sequence` / `SemVer` 择优；
     2. `Stable` 通道在静态索引不可用时经镜像池拉取签名 `releases/latest/download/update-manifest-{platform}.json` 作为无 API 兜底；
     3. GitHub Releases REST API（直连 + `ETag`）作为最终兜底，且异常/HTML/非法 JSON 绝不写入 `ETag` 缓存。
   - 网络韧性增强（`unbound-updater::network` & `error`）：新增 `UpdaterError::{SuspectedHijack, RateLimited}` 与 `is_suspected_hijack()` / `is_rate_limited()` / `is_retryable()` / `is_security_or_integrity_error()`；新增 `MirrorRequestOptions::discovery_read_only(ExpectedContentKind)` 与 `DEFAULT_DISCOVERY_TIMEOUT_SECS`；竞速选池按运营方去重分层，修复地区启发时区短路，签名远程镜像目录拉取启用镜像池，并新增分层连通性探测入口 `MirrorHttpClient::check_connectivity_layered(api_url, mirror_probe_url, custom_discovery_url)`。

## 迁移步骤

1. **适配 `parse_github_releases_json` 返回值**：
   - Before：`let releases = parse_github_releases_json(repo, raw);`
   - After：`let releases = parse_github_releases_json(repo, raw).map_err(UpdaterError::CoreUpdate)?;`
2. **适配 `Ed25519ManifestVerifier::from_configured_release_key()`**：
   - Before：`let verifier = Ed25519ManifestVerifier::from_configured_release_key();`
   - After：`let verifier = Ed25519ManifestVerifier::from_configured_release_key()?;`（如需开发期显式豁免缺钥，改用 `from_configured_release_key_with_policy(true)?`；发布构建请务必注入合法 64 位十六进制 Ed25519 公钥）。
3. **适配 `IncrementalUpdateRequest` 字面量构造**：
   - 补充 `channel_index_urls: Vec::new()` 与 `discovery_high_water_path: None`；宿主如需接入自定义静态通道索引，将镜像/直连可访问的索引 URL 传入 `channel_index_urls`。
4. **适配 `ConnectivityCheckResult` 与分层探测入口**：
   - 下游若以字面量构造或穷举解构 `ConnectivityCheckResult`，需补充 `api_probe: None`、`mirror_probe: None`、`custom_discovery_probe: None`。
   - 诊断页如需区分直连 API、镜像下载与自定义发现源的连通性及劫持状态，请改用 `client.check_connectivity_layered(api_url, mirror_probe_url, custom_discovery_url)`。
5. **适配发现错误分类与 404 语义**：
   - 调用方若此前依赖发现端点 404 返回 `Ok(None)`，需改为显式处理 `err.is_not_found()`、`err.is_rate_limited()`、`err.is_suspected_hijack()` 与 `err.is_network_related()`，并在 UI 层提供对应提示。
6. **适配高水位维护接口（可选）**：
   - 若测试或运维场景需要回滚重放已见 `sequence`，请显式调用 `DiscoveryHighWaterStore::reset_repo(repo)` 或 `reset_all()`，禁止删除检查逻辑。

## 验证要点

- 运行 `cargo check --workspace --all-targets` 确认零编译错误。
- 运行 `cargo nextest run --workspace --no-fail-fast` 确认全部单测与集成测试（零外网依赖）全绿。
- 校验 `docs/migrations/` Frontmatter 与文件名规范：`node .agents/skills/dependency-migrate/scripts/migration-ledger.mjs lint --dir docs/migrations`。
