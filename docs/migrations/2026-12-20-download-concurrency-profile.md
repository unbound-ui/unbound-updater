---
id: 2026-12-20-download-concurrency-profile
kind: new-system
crates:
  - unbound-updater
adrs: []
summary: SharedNetworkProfile 在维持 schema_version = 4 不升版的前提下新增 download: NetworkDownloadConfig（默认 Manual + 1 线程）；DEFAULT_DOWNLOAD_CONNECTIONS 由 4 调整为 1、MAX_DOWNLOAD_CONNECTIONS 由 8 调整为 16、DEFAULT_MIN_CHUNKED_BYTES 由 2 MiB 调整为 4 MiB；新增 ResolvedDownloadConcurrency、GlobalConcurrencyBudget、UpdateProgressSnapshot.active_threads 与 IncrementalUpdateRequest.concurrency 公开契约。
verification:
  - cargo check --workspace --all-targets
  - cargo nextest run -p unbound-updater
  - 确认旧版 v4 JSON/TOML（缺失 download 字段）可无损反序列化并回退为 Manual + manual_threads = 1 + adaptive_max_threads = 0。
---

## 变更摘要

1. **共享下载并发配置（`SharedNetworkProfile.download`，schema v4 向后兼容）**：
   - 保持 `NETWORK_PROFILE_SCHEMA_VERSION = 4` 不升版；
   - 新增 `#[serde(default)] pub download: NetworkDownloadConfig`：
     - `mode: DownloadConcurrencyMode`（`#[serde(rename_all = "snake_case")]`，变体 `Manual` / `Adaptive`，默认 `Manual`）；
     - `manual_threads: u8`（默认 `1`，归一化钳制 `1..=16`）；
     - `adaptive_max_threads: u8`（默认 `0`，表示按设备硬件自动计算 `min(16, max(4, 2 * available_parallelism))`；显式非零时钳制 `2..=16`）；
   - 提供 `NetworkDownloadConfig::normalize()`、`auto_adaptive_max_threads()` 与 `resolve_concurrency() -> ResolvedDownloadConcurrency`。
2. **默认并发与上限调整**：
   - `DEFAULT_DOWNLOAD_CONNECTIONS`：`4` → `1`（默认克制，避免无预期多连接触发限流）；
   - `MAX_DOWNLOAD_CONNECTIONS`：`8` → `16`（硬封顶）；
   - `DEFAULT_MIN_CHUNKED_BYTES`：`2 MiB` → `4 MiB`（小文件优先直走单流）；
   - `DEFAULT_CANDIDATE_MAX_RETRIES`：`2` → `3`（单候选最多尝试 4 次，确保连续 3 次瞬态 `429`/`503` 后第 4 次请求可恢复）。
3. **运行时并发策略与全局并发预算公开契约**：
   - 新增并导出 `ResolvedDownloadConcurrency`（`Fixed(u8)` | `Adaptive { max_connections: u8 }`，默认 `Fixed(1)`）；
   - 新增并导出 `GlobalConcurrencyBudget` 与 `GlobalConcurrencyPermit<'a>`（RAII permit）；
   - `ResumableDownloadRequest` 新增 `concurrency: ResolvedDownloadConcurrency`、`global_budget: Option<Arc<GlobalConcurrencyBudget>>` 与构建器 `with_concurrency(...)`、`with_global_budget(...)`（`with_max_connections(usize)` 同步更新 `concurrency = Fixed(...)`）；
   - `UpdateProgressSnapshot` 新增可选 `active_threads: Option<usize>` 与 `with_active_threads(...)`；
   - `IncrementalUpdateRequest` 新增 `concurrency: Option<ResolvedDownloadConcurrency>`（缺省读取 `SharedNetworkProfile.download.resolve_concurrency()`）。

## 兼容与迁移步骤

1. **旧版 v4 配置档案（JSON/TOML）**：
   - 无需任何手动迁移；缺失 `download` 字段时通过 `#[serde(default)]` 自动回退为 `Manual`、`manual_threads = 1`、`adaptive_max_threads = 0`。
2. **下游构造 `IncrementalUpdateRequest` / `ResumableDownloadRequest`**：
   - 若直接字面量构造 `IncrementalUpdateRequest`，补充 `concurrency: None`（将自动继承档案配置或默认 `Fixed(1)`）；
   - 若通过 `ResumableDownloadRequest::public_read_only(...)` 与 `with_max_connections(...)` 构建，无需改动即可保持兼容。
3. **下游读取进度快照**：
   - 既有 `UpdateProgressSnapshot::new(...)` 调用无需改动，`active_threads` 默认 `None`；如需上报真实活跃连接数，可链式调用 `.with_active_threads(Some(n))`。

## 验证要点

- 确认 `SharedNetworkProfile::default().schema_version == 4` 且默认 `download` 为 `Manual(1)`、`adaptive_max_threads = 0`。
- 确认缺失 `download` 的旧 v4 JSON/TOML 解析后无损回退默认值。
- 确认 `cargo check --workspace --all-targets` 全绿，且零 `tokio` 依赖引入。
