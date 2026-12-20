---
id: 2026-12-20-download-concurrency-profile
kind: new-system
crates:
  - unbound-updater
adrs: []
summary: SharedNetworkProfile 在维持 schema_version = 4 不升版的前提下新增 download: NetworkDownloadConfig（默认 Adaptive + adaptive_max_threads = 0 自动定上限，无 #[serde(default)] 旧配置兼容垫片）；MAX_DOWNLOAD_CONNECTIONS 为 16、DEFAULT_MIN_CHUNKED_BYTES 为 4 MiB；新增 ResolvedDownloadConcurrency（默认 Adaptive 自动上限）、GlobalConcurrencyBudget、UpdateProgressSnapshot.active_threads 与 IncrementalUpdateRequest.concurrency 公开契约。
verification:
  - cargo check --workspace --all-targets
  - cargo nextest run --workspace --no-fail-fast
  - 确认 SharedNetworkProfile::default().download 默认为 Adaptive + manual_threads = 1 + adaptive_max_threads = 0，且缺失 download 字段的旧配置 JSON 不再隐式回退。
---

## 变更摘要

1. **共享下载并发配置（`SharedNetworkProfile.download`，schema v4）**：
   - 保持 `NETWORK_PROFILE_SCHEMA_VERSION = 4` 不升版；
   - 新增必填字段 `pub download: NetworkDownloadConfig`（已移除旧版缺省 `#[serde(default)]` 兼容垫片）：
     - `mode: DownloadConcurrencyMode`（`#[serde(rename_all = "snake_case")]`，变体 `Manual` / `Adaptive`，默认 `Adaptive`）；
     - `manual_threads: u8`（默认 `1`，归一化钳制 `1..=16`）；
     - `adaptive_max_threads: u8`（默认 `0`，表示按设备硬件自动计算 `min(16, max(4, 2 * available_parallelism))`；显式非零时钳制 `2..=16`）；
   - 提供 `NetworkDownloadConfig::normalize()`、`auto_adaptive_max_threads()` 与 `resolve_concurrency() -> ResolvedDownloadConcurrency`。
2. **默认并发与上限调整**：
   - 默认并发模式由手动固定 `1` 线程调整为智能自适应 `Adaptive`（按设备硬件自动计算上限）；
   - `MAX_DOWNLOAD_CONNECTIONS`：`8` → `16`（硬封顶）；
   - `DEFAULT_MIN_CHUNKED_BYTES`：`2 MiB` → `4 MiB`（小文件优先直走单流）；
   - `DEFAULT_CANDIDATE_MAX_RETRIES`：`2` → `3`（单候选最多尝试 4 次，确保连续 3 次瞬态 `429`/`503` 后第 4 次请求可恢复）；
   - 显式传入 `ResolvedDownloadConcurrency::Fixed(1)` 或手动 `manual_threads = 1` 仍严格保持单线程与单连接预算。
3. **运行时并发策略与全局并发预算公开契约**：
   - 新增并导出 `ResolvedDownloadConcurrency`（`Fixed(u8)` | `Adaptive { max_connections: u8 }`，默认 `Adaptive` 自动上限）；
   - 新增并导出 `GlobalConcurrencyBudget` 与 `GlobalConcurrencyPermit<'a>`（RAII permit）；
   - `ResumableDownloadRequest` 新增 `concurrency: ResolvedDownloadConcurrency`、`global_budget: Option<Arc<GlobalConcurrencyBudget>>` 与构建器 `with_concurrency(...)`、`with_global_budget(...)`（`with_max_connections(usize)` 同步更新 `concurrency = Fixed(...)`）；
   - `UpdateProgressSnapshot` 新增可选 `active_threads: Option<usize>` 与 `with_active_threads(...)`；
   - `IncrementalUpdateRequest` 新增 `concurrency: Option<ResolvedDownloadConcurrency>`（缺省解析为 `ResolvedDownloadConcurrency::default()` 即 `Adaptive` 自动上限）。

## 兼容与迁移步骤

1. **旧版 v4 配置档案（JSON/TOML）**：
   - 已移除 `SharedNetworkProfile.download` 上的 `#[serde(default)]` 兼容垫片；持久化配置应包含 `download` 段（推荐 `mode = "adaptive"`、`adaptive_max_threads = 0`、`manual_threads = 1`）。
2. **下游构造 `IncrementalUpdateRequest` / `ResumableDownloadRequest`**：
   - 若直接字面量构造 `IncrementalUpdateRequest`，补充 `concurrency: None`（将默认解析为 `Adaptive` 自动上限，并与 `GlobalConcurrencyBudget` 匹配）；
   - 若通过 `ResumableDownloadRequest::public_read_only(...)` 构建，默认启用 `Adaptive` 自动上限；如需严格单线程，显式调用 `.with_concurrency(ResolvedDownloadConcurrency::Fixed(1))` 或 `.with_max_connections(1)`。
3. **下游读取进度快照**：
   - 既有 `UpdateProgressSnapshot::new(...)` 调用无需改动，`active_threads` 默认 `None`；如需上报真实活跃连接数，可链式调用 `.with_active_threads(Some(n))`。

## 验证要点

- 确认 `SharedNetworkProfile::default().schema_version == 4` 且默认 `download` 为 `Adaptive`、`manual_threads = 1`、`adaptive_max_threads = 0`。
- 确认缺失 `download` 的旧 v4 JSON 不再通过 `#[serde(default)]` 隐式回退。
- 确认显式 `Fixed(1)` 与 `GlobalConcurrencyBudget::new(1)` 仍严格保持单连接上限。
- 确认 `cargo check --workspace --all-targets` 全绿，且零 `tokio` 依赖引入。
