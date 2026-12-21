//! 真实字节进度快照与节流唤醒上报器。
//!
//! 将底层字节流进度以真实 `0.0..=1.0` 比例（严禁区间压缩映射）上报给宿主 UI / `TaskHud`，
//! 并按时间间隔（默认 `>= 16ms`）或进度变化幅度（默认 `>= 0.5%`）节流触发唤醒回调；
//! 阶段跃迁、暂停态与终态（`ReadyToRestart`、`UpToDate`、`Paused`、`Failed`、`Cancelled`）零节流立即透传。

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 默认节流最小时间间隔（16ms，对应 60Hz 刷新上限）。
pub const DEFAULT_PROGRESS_THROTTLE_INTERVAL: Duration = Duration::from_millis(16);

/// 默认节流最小进度变化阈值（0.5%）。
pub const DEFAULT_PROGRESS_MIN_DELTA: f32 = 0.005;

/// 默认会话速率最小采样时间窗口（100ms），避免极短耗时下将瞬时字节直接当作速率。
pub const DEFAULT_MIN_SPEED_SAMPLE_WINDOW: Duration = Duration::from_millis(100);

/// 默认会话速率指数移动平均（EMA）平滑系数（`0.0 < alpha <= 1.0`）。
pub const DEFAULT_SPEED_EMA_ALPHA: f64 = 0.35;

/// 主导下载源切换的默认最小稳定窗口（1.5s），防止多源并发逐包闪烁。
pub const DEFAULT_SOURCE_SWITCH_DEBOUNCE: Duration = Duration::from_millis(1500);

/// 活跃传输源判定窗口（5s）；窗口内无新样本的源不计入活跃源数量。
pub const DEFAULT_SOURCE_ACTIVE_WINDOW: Duration = Duration::from_secs(5);

/// 同一源样本合并时间桶（50ms），避免高频分片读包导致队列膨胀。
const SOURCE_SAMPLE_COALESCE_WINDOW: Duration = Duration::from_millis(50);

/// 更新进度所处阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateProgressPhase {
    /// 正在检查远端清单与版本。
    Checking,
    /// 正在下载增量补丁、单文件归档或兜底整包。
    Downloading,
    /// 已被用户主动暂停（保留 `.part` 与下载缓存以支持继续下载）。
    Paused,
    /// 正在校验 SHA-256 与可选 Ed25519 签名。
    Verifying,
    /// 正在还原差分并写入隔离暂存目录。
    Staging,
    /// 已落盘待应用事务，等待显式重启或退出钩子交接。
    ReadyToRestart,
    /// 当前已是最新版本。
    UpToDate,
    /// 发生错误并终止。
    Failed,
    /// 被用户主动取消。
    Cancelled,
}

impl UpdateProgressPhase {
    /// 是否属于终态或挂起态（终态与暂停态始终绕过节流立即推送）。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::ReadyToRestart | Self::UpToDate | Self::Paused | Self::Failed | Self::Cancelled
        )
    }
}

/// 单次推送给 UI 的真实进度快照。
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateProgressSnapshot {
    /// 关联的更新任务 ID。
    pub job_id: u64,
    /// 当前更新阶段。
    pub phase: UpdateProgressPhase,
    /// 已下载字节数。
    pub downloaded_bytes: u64,
    /// 总预期字节数（未知总长时为 `None`）。
    pub total_bytes: Option<u64>,
    /// 真实 `0.0..=1.0` 进度比例（未知总长时为 `None`）。
    pub progress: Option<f32>,
    /// 当前估算下载速率（字节/秒，基于本次会话增量字节平滑计算）。
    pub bytes_per_sec: u64,
    /// 当前阶段详情（英文基础描述，供 UI 展示或映射）。
    pub stage_detail: String,
    /// 当前命中的主导镜像规则名称（直连原站时为 `None`）。
    pub active_mirror_name: Option<String>,
    /// 当前活跃传输源数量（直连原站计为独立源；非下载或未统计时为 `None`）。
    pub active_source_count: Option<usize>,
    /// 当前真实活跃下载连接线程数（非下载或未统计时为 `None`）。
    pub active_threads: Option<usize>,
}

impl UpdateProgressSnapshot {
    /// 根据已下载字节与总字节计算严格钳制在 `0.0..=1.0` 的真实进度。
    #[must_use]
    pub fn compute_ratio(downloaded_bytes: u64, total_bytes: Option<u64>) -> Option<f32> {
        let total = total_bytes?;
        if total == 0 {
            return Some(1.0);
        }
        let ratio = (downloaded_bytes as f64 / total as f64) as f32;
        Some(ratio.clamp(0.0, 1.0))
    }

    /// 构造指定阶段的进度快照（向后兼容既有 7 参数调用，默认 `active_source_count = None`、`active_threads = None`）。
    #[must_use]
    pub fn new(
        job_id: u64,
        phase: UpdateProgressPhase,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        bytes_per_sec: u64,
        stage_detail: impl Into<String>,
        active_mirror_name: Option<String>,
    ) -> Self {
        Self {
            job_id,
            phase,
            downloaded_bytes,
            total_bytes,
            progress: Self::compute_ratio(downloaded_bytes, total_bytes),
            bytes_per_sec,
            stage_detail: stage_detail.into(),
            active_mirror_name,
            active_source_count: None,
            active_threads: None,
        }
    }

    /// 设置当前活跃传输源数量（链式构造，保持向后兼容）。
    #[must_use]
    pub const fn with_active_source_count(mut self, count: Option<usize>) -> Self {
        self.active_source_count = count;
        self
    }

    /// 设置当前真实活跃下载连接线程数（链式构造，保持向后兼容）。
    #[must_use]
    pub const fn with_active_threads(mut self, count: Option<usize>) -> Self {
        self.active_threads = count;
        self
    }
}

/// 进度回调与主事件循环唤醒接收端。
pub type ProgressSink = Arc<dyn Fn(UpdateProgressSnapshot) + Send + Sync>;

#[derive(Debug)]
struct ThrottleState {
    last_emit_at: Option<Instant>,
    last_job_id: Option<u64>,
    last_phase: Option<UpdateProgressPhase>,
    last_progress: Option<f32>,
}

/// 线程安全的节流进度上报器。
///
/// 满足以下契约：
/// 1. 仅当距上次触发 `>= min_interval`（默认 `16ms`）或进度变化 `>= min_delta`（默认 `0.5%`）
///    时触发回调，避免高频字节流导致主事件循环唤醒风暴；
/// 2. 任务 ID 切换、阶段变化、暂停态或终态始终零节流立即触发。
#[derive(Clone)]
pub struct ThrottledProgressReporter {
    sink: ProgressSink,
    min_interval: Duration,
    min_delta: f32,
    state: Arc<Mutex<ThrottleState>>,
}

impl std::fmt::Debug for ThrottledProgressReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThrottledProgressReporter")
            .field("min_interval", &self.min_interval)
            .field("min_delta", &self.min_delta)
            .finish_non_exhaustive()
    }
}

impl ThrottledProgressReporter {
    /// 使用默认节流阈值（`16ms` / `0.5%`）构造上报器。
    #[must_use]
    pub fn new(sink: ProgressSink) -> Self {
        Self::with_thresholds(
            sink,
            DEFAULT_PROGRESS_THROTTLE_INTERVAL,
            DEFAULT_PROGRESS_MIN_DELTA,
        )
    }

    /// 使用自定义节流阈值构造上报器。
    #[must_use]
    pub fn with_thresholds(sink: ProgressSink, min_interval: Duration, min_delta: f32) -> Self {
        Self {
            sink,
            min_interval,
            min_delta: min_delta.max(0.0),
            state: Arc::new(Mutex::new(ThrottleState {
                last_emit_at: None,
                last_job_id: None,
                last_phase: None,
                last_progress: None,
            })),
        }
    }

    /// 构造空操作上报器（丢弃所有快照）。
    #[must_use]
    pub fn noop() -> Self {
        Self::new(Arc::new(|_| {}))
    }

    /// 以当前单调时钟上报快照；返回是否实际触发了下游回调。
    pub fn report(&self, snapshot: UpdateProgressSnapshot) -> bool {
        self.report_at(snapshot, Instant::now())
    }

    /// 以显式时间戳上报快照（便于确定性单元测试）。
    pub fn report_at(&self, mut snapshot: UpdateProgressSnapshot, now: Instant) -> bool {
        if let Some(p) = snapshot.progress {
            snapshot.progress = Some(p.clamp(0.0, 1.0));
        }

        let should_emit = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let job_changed = guard.last_job_id != Some(snapshot.job_id);
            let phase_changed = guard.last_phase != Some(snapshot.phase);
            let is_terminal = snapshot.phase.is_terminal();
            let interval_elapsed = guard
                .last_emit_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= self.min_interval);
            let delta_exceeded = match (guard.last_progress, snapshot.progress) {
                (Some(prev), Some(curr)) => (curr - prev).abs() >= self.min_delta,
                (None, Some(_)) => true,
                _ => false,
            };

            let emit =
                is_terminal || job_changed || phase_changed || interval_elapsed || delta_exceeded;
            if emit {
                guard.last_emit_at = Some(now);
                guard.last_job_id = Some(snapshot.job_id);
                guard.last_phase = Some(snapshot.phase);
                guard.last_progress = snapshot.progress;
            }
            emit
        };

        if should_emit {
            (self.sink)(snapshot);
        }
        should_emit
    }
}

/// 会话增量速率平滑计算器（基于起始基线饱和减法 + 最小采样窗口 + EMA 平滑）。
///
/// 避免断点续传恢复时把 `.part` 历史存量字节计入本次下载速率，
/// 并在耗时极短（`< min_sample_window`）时拒绝将累计字节直接当作速率返回。
#[derive(Debug, Clone)]
pub(crate) struct SessionSpeedTracker {
    session_started_at: Instant,
    last_sample_at: Option<Instant>,
    session_baseline: u64,
    baseline_initialized: bool,
    last_session_bytes: u64,
    smoothed_bps: f64,
    min_sample_window: Duration,
    ema_alpha: f64,
}

impl SessionSpeedTracker {
    /// 构造默认速率跟踪器（首次采样时自动锁定起始基线）。
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(started_at: Instant) -> Self {
        Self::with_config(
            started_at,
            None,
            DEFAULT_MIN_SPEED_SAMPLE_WINDOW,
            DEFAULT_SPEED_EMA_ALPHA,
        )
    }

    /// 构造显式基线的速率跟踪器（用于已知断点续传 `.part` 存量字节的场景）。
    #[must_use]
    pub(crate) fn with_baseline(started_at: Instant, baseline_bytes: u64) -> Self {
        Self::with_config(
            started_at,
            Some(baseline_bytes),
            DEFAULT_MIN_SPEED_SAMPLE_WINDOW,
            DEFAULT_SPEED_EMA_ALPHA,
        )
    }

    /// 使用自定义窗口与 EMA 平滑系数构造速率跟踪器。
    #[must_use]
    pub(crate) fn with_config(
        started_at: Instant,
        baseline_bytes: Option<u64>,
        min_sample_window: Duration,
        ema_alpha: f64,
    ) -> Self {
        let (session_baseline, baseline_initialized, last_sample_at) = match baseline_bytes {
            Some(base) => (base, true, Some(started_at)),
            None => (0, false, None),
        };
        Self {
            session_started_at: started_at,
            last_sample_at,
            session_baseline,
            baseline_initialized,
            last_session_bytes: 0,
            smoothed_bps: 0.0,
            min_sample_window,
            ema_alpha: ema_alpha.clamp(0.01, 1.0),
        }
    }

    /// 以显式时间戳记录当前累计已落盘字节数，返回平滑后的会话增量速率（字节/秒）。
    pub(crate) fn record_at(&mut self, total_bytes: u64, now: Instant) -> u64 {
        if !self.baseline_initialized {
            self.session_baseline = total_bytes;
            self.baseline_initialized = true;
            self.last_sample_at = Some(now);
            self.last_session_bytes = 0;
            return 0;
        }

        let session_bytes = total_bytes.saturating_sub(self.session_baseline);
        if session_bytes < self.last_session_bytes {
            // 文件回退或重新下载（如差分降级单文件归档）时重置采样起点
            self.last_session_bytes = session_bytes;
            self.last_sample_at = Some(now);
            return self.current_speed();
        }

        let elapsed = match self.last_sample_at {
            Some(prev) => now.saturating_duration_since(prev),
            None => now.saturating_duration_since(self.session_started_at),
        };
        if elapsed < self.min_sample_window {
            // 耗时极短时不以累计字节或除以极小时间窗作为速率
            return self.current_speed();
        }

        let delta_bytes = session_bytes.saturating_sub(self.last_session_bytes);
        let instant_bps = delta_bytes as f64 / elapsed.as_secs_f64();
        if self.smoothed_bps <= 0.0 {
            self.smoothed_bps = instant_bps;
        } else {
            self.smoothed_bps =
                self.ema_alpha * instant_bps + (1.0 - self.ema_alpha) * self.smoothed_bps;
        }

        self.last_sample_at = Some(now);
        self.last_session_bytes = session_bytes;
        self.current_speed()
    }

    /// 返回当前平滑后的速率（字节/秒）。
    #[must_use]
    pub(crate) fn current_speed(&self) -> u64 {
        if self.smoothed_bps.is_finite() && self.smoothed_bps > 0.0 {
            self.smoothed_bps.round() as u64
        } else {
            0
        }
    }

    /// 返回当前锁定的会话起始基线字节数。
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn session_baseline(&self) -> u64 {
        self.session_baseline
    }
}

#[derive(Debug, Clone)]
struct SourceByteSample {
    recorded_at: Instant,
    source: Option<String>,
    bytes: u64,
}

/// 多源并发主导源防抖与活跃源数量统计器。
///
/// - 直连原站（`None`）与每个镜像名称（`Some(name)`）各自计为独立活跃源；
/// - 仅统计活跃时间窗口（默认 `5s`）内的字节占比，选出主导源；
/// - 主导源切换受最小防抖窗口（默认 `1.5s`）保护，避免逐包闪烁。
#[derive(Debug, Clone)]
pub(crate) struct DominantSourceTracker {
    switch_debounce: Duration,
    active_window: Duration,
    samples: VecDeque<SourceByteSample>,
    current_dominant: Option<String>,
    dominant_initialized: bool,
    last_switch_at: Option<Instant>,
}

impl Default for DominantSourceTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DominantSourceTracker {
    /// 使用默认防抖窗口（`1.5s`）与活跃窗口（`5s`）构造跟踪器。
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_windows(DEFAULT_SOURCE_SWITCH_DEBOUNCE, DEFAULT_SOURCE_ACTIVE_WINDOW)
    }

    /// 使用自定义防抖窗口与活跃窗口构造跟踪器。
    #[must_use]
    pub(crate) fn with_windows(switch_debounce: Duration, active_window: Duration) -> Self {
        Self {
            switch_debounce,
            active_window,
            samples: VecDeque::new(),
            current_dominant: None,
            dominant_initialized: false,
            last_switch_at: None,
        }
    }

    /// 以显式时间戳记录一次源传输样本，返回 `(防抖后的主导源, 当前活跃源数量)`。
    pub(crate) fn record_at(
        &mut self,
        source: Option<&str>,
        delta_bytes: u64,
        now: Instant,
    ) -> (Option<String>, usize) {
        self.prune_expired(now);

        let normalized = source.map(ToOwned::to_owned);
        if let Some(last) = self.samples.back_mut()
            && last.source == normalized
            && now.saturating_duration_since(last.recorded_at) <= SOURCE_SAMPLE_COALESCE_WINDOW
        {
            last.bytes = last.bytes.saturating_add(delta_bytes);
            last.recorded_at = now;
        } else {
            self.samples.push_back(SourceByteSample {
                recorded_at: now,
                source: normalized,
                bytes: delta_bytes,
            });
        }

        let mut bytes_by_source: BTreeMap<Option<String>, u64> = BTreeMap::new();
        for sample in &self.samples {
            let entry = bytes_by_source.entry(sample.source.clone()).or_insert(0);
            *entry = entry.saturating_add(sample.bytes);
        }

        let active_count = bytes_by_source.len();
        if let Some((candidate_source, _)) =
            bytes_by_source
                .iter()
                .max_by(|(src_a, bytes_a), (src_b, bytes_b)| {
                    bytes_a.cmp(bytes_b).then_with(|| {
                        let a_is_curr = **src_a == self.current_dominant;
                        let b_is_curr = **src_b == self.current_dominant;
                        a_is_curr.cmp(&b_is_curr)
                    })
                })
        {
            if !self.dominant_initialized {
                self.current_dominant.clone_from(candidate_source);
                self.dominant_initialized = true;
                self.last_switch_at = Some(now);
            } else if *candidate_source != self.current_dominant {
                let can_switch = self
                    .last_switch_at
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= self.switch_debounce);
                if can_switch {
                    self.current_dominant.clone_from(candidate_source);
                    self.last_switch_at = Some(now);
                }
            }
        }

        (self.current_dominant.clone(), active_count)
    }

    fn prune_expired(&mut self, now: Instant) {
        while let Some(front) = self.samples.front() {
            if now.saturating_duration_since(front.recorded_at) > self.active_window {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_respects_interval_delta_and_terminal_bypass() {
        let emitted = Arc::new(Mutex::new(Vec::<UpdateProgressSnapshot>::new()));
        let emitted_clone = Arc::clone(&emitted);
        let reporter = ThrottledProgressReporter::new(Arc::new(move |snap| {
            emitted_clone.lock().unwrap().push(snap);
        }));

        let t0 = Instant::now();
        // 首次上报应立即透传
        assert!(reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Downloading,
                100,
                Some(100_000),
                1024,
                "downloading",
                None,
            ),
            t0,
        ));
        // 5ms 后仅变化 0.1%（< 0.5%），应被节流抑制
        assert!(!reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Downloading,
                200,
                Some(100_000),
                1024,
                "downloading",
                None,
            ),
            t0 + Duration::from_millis(5),
        ));
        // 8ms 后变化 0.6%（>= 0.5%），应立即触发
        assert!(reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Downloading,
                800,
                Some(100_000),
                2048,
                "downloading",
                None,
            ),
            t0 + Duration::from_millis(8),
        ));
        // 16ms 后即使进度几乎未变也应触发
        assert!(reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Downloading,
                810,
                Some(100_000),
                2048,
                "downloading",
                None,
            ),
            t0 + Duration::from_millis(25),
        ));
        // 1ms 后终态 ReadyToRestart 必须零节流透传
        assert!(reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::ReadyToRestart,
                100_000,
                Some(100_000),
                0,
                "ready to restart",
                None,
            ),
            t0 + Duration::from_millis(26),
        ));

        let items = emitted.lock().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].progress, Some(0.001));
        assert_eq!(items[3].phase, UpdateProgressPhase::ReadyToRestart);
        assert_eq!(items[3].progress, Some(1.0));
    }

    #[test]
    fn compute_ratio_clamps_to_unit_interval() {
        assert_eq!(UpdateProgressSnapshot::compute_ratio(0, None), None);
        assert_eq!(
            UpdateProgressSnapshot::compute_ratio(50, Some(0)),
            Some(1.0)
        );
        assert_eq!(
            UpdateProgressSnapshot::compute_ratio(150, Some(100)),
            Some(1.0)
        );
        assert_eq!(
            UpdateProgressSnapshot::compute_ratio(25, Some(100)),
            Some(0.25)
        );
    }

    #[test]
    fn snapshot_with_active_source_count_preserves_default_none() {
        let snap = UpdateProgressSnapshot::new(
            7,
            UpdateProgressPhase::Downloading,
            50,
            Some(100),
            1024,
            "downloading",
            Some(String::from("Mirror A")),
        );
        assert_eq!(snap.active_source_count, None);

        let with_sources = snap.with_active_source_count(Some(3));
        assert_eq!(with_sources.active_source_count, Some(3));
        assert_eq!(with_sources.active_mirror_name.as_deref(), Some("Mirror A"));
    }

    #[test]
    fn session_speed_tracker_excludes_resume_baseline_and_guards_short_elapsed() {
        let t0 = Instant::now();
        // 模拟断点续传：已有 50 MB 历史落盘字节
        let baseline = 50_000_000;
        let mut tracker = SessionSpeedTracker::with_baseline(t0, baseline);
        assert_eq!(tracker.session_baseline(), baseline);

        // 恢复瞬间（仅 1ms）上报累计 50_032_768 字节，绝不能把历史字节或瞬时字节当速率
        assert_eq!(
            tracker.record_at(baseline + 32_768, t0 + Duration::from_millis(1)),
            0
        );
        // 50ms 仍小于最小采样窗口（100ms），保持 0
        assert_eq!(
            tracker.record_at(baseline + 100_000, t0 + Duration::from_millis(50)),
            0
        );
        // 200ms 后本次会话新增 200_000 字节 -> 1_000_000 B/s（绝非 251_000_000 B/s）
        assert_eq!(
            tracker.record_at(baseline + 200_000, t0 + Duration::from_millis(200)),
            1_000_000
        );
        // 再过 200ms 新增 400_000 字节（瞬时 2_000_000 B/s），经 EMA（alpha=0.35）平滑为 1_350_000 B/s
        assert_eq!(
            tracker.record_at(baseline + 600_000, t0 + Duration::from_millis(400)),
            1_350_000
        );
    }

    #[test]
    fn session_speed_tracker_auto_locks_first_sample_baseline() {
        let t0 = Instant::now();
        let mut tracker = SessionSpeedTracker::new(t0);

        // 未预置基线时，首次样本锁定基线并返回 0
        assert_eq!(tracker.record_at(10_000_000, t0), 0);
        assert_eq!(tracker.session_baseline(), 10_000_000);

        // 500ms 后新增 500_000 字节 -> 1_000_000 B/s
        assert_eq!(
            tracker.record_at(10_500_000, t0 + Duration::from_millis(500)),
            1_000_000
        );
    }

    #[test]
    fn session_speed_tracker_saturates_when_bytes_dip() {
        let t0 = Instant::now();
        let mut tracker = SessionSpeedTracker::with_baseline(t0, 1_000);
        assert_eq!(
            tracker.record_at(2_000, t0 + Duration::from_millis(200)),
            5_000
        );
        // 降级重置导致字节回退时不会下溢 panic，保留先前平滑值
        assert_eq!(
            tracker.record_at(500, t0 + Duration::from_millis(300)),
            5_000
        );
    }

    #[test]
    fn dominant_source_tracker_debounces_switches_and_counts_direct_origin() {
        let t0 = Instant::now();
        let mut tracker = DominantSourceTracker::new();

        // 首个样本为 Mirror A
        assert_eq!(
            tracker.record_at(Some("Mirror A"), 32_768, t0),
            (Some(String::from("Mirror A")), 1)
        );
        // 100ms 后直连原站（None）传输更大字节，但仍在 1.5s 防抖窗口内 -> 主导源不切换，活跃源为 2
        assert_eq!(
            tracker.record_at(None, 262_144, t0 + Duration::from_millis(100)),
            (Some(String::from("Mirror A")), 2)
        );
        // 500ms 后 Mirror B 加入并发 -> 仍不切换主导源，活跃源为 3
        assert_eq!(
            tracker.record_at(Some("Mirror B"), 65_536, t0 + Duration::from_millis(500)),
            (Some(String::from("Mirror A")), 3)
        );
        // 超过 1.5s 防抖窗口后，直连原站字节占比最高 -> 切换主导源为 None
        assert_eq!(
            tracker.record_at(None, 32_768, t0 + Duration::from_millis(1600)),
            (None, 3)
        );
        // 超过 5s 活跃窗口后，早先的 Mirror A 与 Mirror B 样本过期 -> 仅剩直连原站（1 个活跃源）
        assert_eq!(
            tracker.record_at(None, 32_768, t0 + Duration::from_millis(6200)),
            (None, 1)
        );
    }
}
