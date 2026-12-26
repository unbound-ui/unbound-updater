use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_PROGRESS_THROTTLE_INTERVAL: Duration = Duration::from_millis(16);

pub const DEFAULT_PROGRESS_MIN_DELTA: f32 = 0.005;

pub const DEFAULT_MIN_SPEED_SAMPLE_WINDOW: Duration = Duration::from_millis(100);

pub const DEFAULT_SPEED_EMA_ALPHA: f64 = 0.35;

pub const DEFAULT_SOURCE_SWITCH_DEBOUNCE: Duration = Duration::from_millis(1500);

pub const DEFAULT_SOURCE_ACTIVE_WINDOW: Duration = Duration::from_secs(5);

const SOURCE_SAMPLE_COALESCE_WINDOW: Duration = Duration::from_millis(50);

const DEFAULT_MAX_SOURCE_SAMPLES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateProgressPhase {
    Checking,
    Downloading,
    Paused,
    Verifying,
    Staging,
    ReadyToRestart,
    UpToDate,
    Failed,
    Cancelled,
}

impl UpdateProgressPhase {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::ReadyToRestart | Self::UpToDate | Self::Paused | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateProgressSnapshot {
    pub job_id: u64,
    pub phase: UpdateProgressPhase,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub progress: Option<f32>,
    pub bytes_per_sec: u64,
    pub stage_detail: String,
    pub active_mirror_name: Option<String>,
    pub active_source_count: Option<usize>,
    pub active_threads: Option<usize>,
}

impl UpdateProgressSnapshot {
    #[must_use]
    pub fn compute_ratio(downloaded_bytes: u64, total_bytes: Option<u64>) -> Option<f32> {
        let total = total_bytes?;
        if total == 0 || downloaded_bytes >= total {
            return Some(1.0);
        }
        let ratio = (downloaded_bytes as f64 / total as f64) as f32;
        if ratio.is_nan() {
            return Some(0.0);
        }
        Some(ratio.clamp(0.0, 1.0))
    }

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

    #[must_use]
    pub const fn with_active_source_count(mut self, count: Option<usize>) -> Self {
        self.active_source_count = count;
        self
    }

    #[must_use]
    pub const fn with_active_threads(mut self, count: Option<usize>) -> Self {
        self.active_threads = count;
        self
    }
}

pub type ProgressSink = Arc<dyn Fn(UpdateProgressSnapshot) + Send + Sync>;

#[derive(Debug)]
struct ThrottleState {
    last_emit_at: Option<Instant>,
    last_job_id: Option<u64>,
    last_phase: Option<UpdateProgressPhase>,
    last_progress: Option<f32>,
}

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
    #[must_use]
    pub fn new(sink: ProgressSink) -> Self {
        Self::with_thresholds(
            sink,
            DEFAULT_PROGRESS_THROTTLE_INTERVAL,
            DEFAULT_PROGRESS_MIN_DELTA,
        )
    }

    #[must_use]
    pub fn with_thresholds(sink: ProgressSink, min_interval: Duration, min_delta: f32) -> Self {
        let sanitized_delta = if min_delta.is_nan() {
            DEFAULT_PROGRESS_MIN_DELTA
        } else {
            min_delta.max(0.0)
        };
        Self {
            sink,
            min_interval,
            min_delta: sanitized_delta,
            state: Arc::new(Mutex::new(ThrottleState {
                last_emit_at: None,
                last_job_id: None,
                last_phase: None,
                last_progress: None,
            })),
        }
    }

    #[must_use]
    pub fn noop() -> Self {
        Self::new(Arc::new(|_| {}))
    }

    pub fn report(&self, snapshot: UpdateProgressSnapshot) -> bool {
        self.report_at(snapshot, Instant::now())
    }

    pub fn report_at(&self, mut snapshot: UpdateProgressSnapshot, now: Instant) -> bool {
        snapshot.progress = match snapshot.progress {
            Some(p) if p.is_nan() => UpdateProgressSnapshot::compute_ratio(
                snapshot.downloaded_bytes,
                snapshot.total_bytes,
            ),
            Some(p) => Some(p.clamp(0.0, 1.0)),
            None => None,
        };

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
                guard.last_emit_at = Some(guard.last_emit_at.map_or(now, |prev| prev.max(now)));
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

    #[must_use]
    pub(crate) fn with_baseline(started_at: Instant, baseline_bytes: u64) -> Self {
        Self::with_config(
            started_at,
            Some(baseline_bytes),
            DEFAULT_MIN_SPEED_SAMPLE_WINDOW,
            DEFAULT_SPEED_EMA_ALPHA,
        )
    }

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
        let sanitized_alpha = if ema_alpha.is_finite() {
            ema_alpha.clamp(0.01, 1.0)
        } else {
            DEFAULT_SPEED_EMA_ALPHA
        };
        Self {
            session_started_at: started_at,
            last_sample_at,
            session_baseline,
            baseline_initialized,
            last_session_bytes: 0,
            smoothed_bps: 0.0,
            min_sample_window,
            ema_alpha: sanitized_alpha,
        }
    }

    pub(crate) fn record_at(&mut self, total_bytes: u64, now: Instant) -> u64 {
        if !self.baseline_initialized {
            self.session_baseline = total_bytes;
            self.baseline_initialized = true;
            self.last_sample_at = Some(now.max(self.session_started_at));
            self.last_session_bytes = 0;
            return 0;
        }

        if let Some(prev) = self.last_sample_at
            && now < prev
        {
            return self.current_speed();
        }

        if total_bytes < self.session_baseline {
            self.session_baseline = total_bytes;
            self.last_session_bytes = 0;
            self.last_sample_at = Some(self.last_sample_at.map_or(now, |prev| prev.max(now)));
            return self.current_speed();
        }

        let session_bytes = total_bytes.saturating_sub(self.session_baseline);
        if session_bytes < self.last_session_bytes {
            self.last_session_bytes = session_bytes;
            self.last_sample_at = Some(self.last_sample_at.map_or(now, |prev| prev.max(now)));
            return self.current_speed();
        }

        let elapsed = match self.last_sample_at {
            Some(prev) => now.saturating_duration_since(prev),
            None => now.saturating_duration_since(self.session_started_at),
        };
        if elapsed.is_zero() || elapsed < self.min_sample_window {
            return self.current_speed();
        }

        let elapsed_secs = elapsed.as_secs_f64();
        if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
            return self.current_speed();
        }

        let delta_bytes = session_bytes.saturating_sub(self.last_session_bytes);
        let instant_bps = delta_bytes as f64 / elapsed_secs;
        if !instant_bps.is_finite() {
            return self.current_speed();
        }

        let next_smoothed = if self.smoothed_bps <= 0.0 {
            instant_bps
        } else {
            self.ema_alpha * instant_bps + (1.0 - self.ema_alpha) * self.smoothed_bps
        };
        if next_smoothed.is_finite() {
            self.smoothed_bps = next_smoothed.min(u64::MAX as f64);
        }

        self.last_sample_at = Some(now);
        self.last_session_bytes = session_bytes;
        self.current_speed()
    }

    #[must_use]
    pub(crate) fn current_speed(&self) -> u64 {
        if self.smoothed_bps.is_finite() && self.smoothed_bps > 0.0 {
            self.smoothed_bps.round().clamp(0.0, u64::MAX as f64) as u64
        } else {
            0
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn session_baseline(&self) -> u64 {
        self.session_baseline
    }
}

#[derive(Debug, Clone, Copy)]
struct SourceByteSample {
    recorded_at: Instant,
    source_idx: usize,
    bytes: u64,
}

#[derive(Debug, Clone)]
struct SourceSlot {
    name: Option<String>,
    active_samples: usize,
    window_bytes: u64,
    saturated: bool,
}

#[derive(Debug, Clone)]
struct SampleRing {
    buf: Vec<Option<SourceByteSample>>,
    head: usize,
    len: usize,
    capacity: usize,
}

impl SampleRing {
    #[must_use]
    fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::new(),
            head: 0,
            len: 0,
            capacity: capacity.max(1),
        }
    }

    #[must_use]
    const fn is_full(&self) -> bool {
        self.len >= self.capacity
    }

    #[cfg(test)]
    #[must_use]
    const fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    #[must_use]
    const fn capacity(&self) -> usize {
        self.capacity
    }

    #[must_use]
    fn front(&self) -> Option<&SourceByteSample> {
        if self.len == 0 {
            return None;
        }
        self.buf.get(self.head).and_then(Option::as_ref)
    }

    fn pop_front(&mut self) -> Option<SourceByteSample> {
        if self.len == 0 {
            return None;
        }
        let item = self.buf[self.head].take();
        self.head = (self.head + 1) % self.capacity;
        self.len -= 1;
        item
    }

    fn push_back(&mut self, sample: SourceByteSample) {
        if self.buf.is_empty() {
            self.buf.resize(self.capacity, None);
        }
        debug_assert!(self.len < self.capacity);
        let tail = (self.head + self.len) % self.capacity;
        self.buf[tail] = Some(sample);
        self.len += 1;
    }

    fn coalesce_recent(
        &mut self,
        source_idx: usize,
        delta_bytes: u64,
        now: Instant,
        coalesce_window: Duration,
    ) -> bool {
        for offset in 0..self.len {
            let idx = (self.head + self.len - 1 - offset) % self.capacity;
            if let Some(sample) = self.buf[idx].as_mut() {
                if now.saturating_duration_since(sample.recorded_at) > coalesce_window {
                    break;
                }
                if sample.source_idx == source_idx {
                    sample.bytes = sample.bytes.saturating_add(delta_bytes);
                    return true;
                }
            }
        }
        false
    }

    fn recompute_source_bytes(&self, source_idx: usize) -> (u64, bool) {
        let mut total = 0u64;
        let mut saturated = false;
        for offset in 0..self.len {
            let idx = (self.head + offset) % self.capacity;
            if let Some(sample) = self.buf[idx]
                && sample.source_idx == source_idx
            {
                match total.checked_add(sample.bytes) {
                    Some(sum) => total = sum,
                    None => {
                        total = u64::MAX;
                        saturated = true;
                    }
                }
            }
        }
        (total, saturated)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DominantSourceTracker {
    switch_debounce: Duration,
    active_window: Duration,
    samples: SampleRing,
    sources: Vec<SourceSlot>,
    current_dominant: Option<String>,
    dominant_initialized: bool,
    last_switch_at: Option<Instant>,
    last_recorded_at: Option<Instant>,
}

impl Default for DominantSourceTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DominantSourceTracker {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_windows(DEFAULT_SOURCE_SWITCH_DEBOUNCE, DEFAULT_SOURCE_ACTIVE_WINDOW)
    }

    #[must_use]
    pub(crate) fn with_windows(switch_debounce: Duration, active_window: Duration) -> Self {
        Self::with_windows_and_capacity(switch_debounce, active_window, DEFAULT_MAX_SOURCE_SAMPLES)
    }

    #[must_use]
    pub(crate) fn with_windows_and_capacity(
        switch_debounce: Duration,
        active_window: Duration,
        max_samples: usize,
    ) -> Self {
        let cap = max_samples.max(1);
        Self {
            switch_debounce,
            active_window,
            samples: SampleRing::with_capacity(cap),
            sources: Vec::new(),
            current_dominant: None,
            dominant_initialized: false,
            last_switch_at: None,
            last_recorded_at: None,
        }
    }

    pub(crate) fn record_at(
        &mut self,
        source: Option<&str>,
        delta_bytes: u64,
        now: Instant,
    ) -> (Option<String>, usize) {
        let (_, active_count) = self.record_ref_at(source, delta_bytes, now);
        (self.current_dominant.clone(), active_count)
    }

    pub(crate) fn record_ref_at(
        &mut self,
        source: Option<&str>,
        delta_bytes: u64,
        now: Instant,
    ) -> (Option<&str>, usize) {
        let effective_now = self.last_recorded_at.map_or(now, |prev| prev.max(now));
        self.last_recorded_at = Some(effective_now);

        self.prune_expired(effective_now);

        if let Some(existing_idx) = self.find_source_slot(source) {
            if self.samples.coalesce_recent(
                existing_idx,
                delta_bytes,
                effective_now,
                SOURCE_SAMPLE_COALESCE_WINDOW,
            ) {
                self.add_slot_bytes(existing_idx, delta_bytes);
            } else {
                if self.samples.is_full() {
                    self.evict_oldest();
                }
                self.samples.push_back(SourceByteSample {
                    recorded_at: effective_now,
                    source_idx: existing_idx,
                    bytes: delta_bytes,
                });
                self.sources[existing_idx].active_samples += 1;
                self.add_slot_bytes(existing_idx, delta_bytes);
            }
        } else {
            if self.samples.is_full() {
                self.evict_oldest();
            }
            let source_idx = self.intern_source_slot(source);
            self.samples.push_back(SourceByteSample {
                recorded_at: effective_now,
                source_idx,
                bytes: delta_bytes,
            });
            self.sources[source_idx].active_samples += 1;
            self.add_slot_bytes(source_idx, delta_bytes);
        }

        let mut active_count = 0usize;
        let mut best_idx: Option<usize> = None;
        for (idx, slot) in self.sources.iter().enumerate() {
            if slot.active_samples == 0 {
                continue;
            }
            active_count += 1;
            let is_better = match best_idx {
                None => true,
                Some(curr_best) => {
                    let best = &self.sources[curr_best];
                    slot.window_bytes
                        .cmp(&best.window_bytes)
                        .then_with(|| {
                            let a_is_curr =
                                slot.name.as_deref() == self.current_dominant.as_deref();
                            let b_is_curr =
                                best.name.as_deref() == self.current_dominant.as_deref();
                            a_is_curr.cmp(&b_is_curr)
                        })
                        .then_with(|| slot.name.as_deref().cmp(&best.name.as_deref()))
                        .is_gt()
                }
            };
            if is_better {
                best_idx = Some(idx);
            }
        }

        if let Some(candidate_idx) = best_idx {
            let candidate_name = self.sources[candidate_idx].name.as_deref();
            if !self.dominant_initialized {
                assign_opt_str(&mut self.current_dominant, candidate_name);
                self.dominant_initialized = true;
                self.last_switch_at = Some(effective_now);
            } else if candidate_name != self.current_dominant.as_deref() {
                let can_switch = self.last_switch_at.is_none_or(|prev| {
                    effective_now.saturating_duration_since(prev) >= self.switch_debounce
                });
                if can_switch {
                    assign_opt_str(&mut self.current_dominant, candidate_name);
                    self.last_switch_at = Some(effective_now);
                }
            }
        }

        (self.current_dominant.as_deref(), active_count)
    }

    fn find_source_slot(&self, source: Option<&str>) -> Option<usize> {
        self.sources
            .iter()
            .position(|slot| slot.name.as_deref() == source)
    }

    fn intern_source_slot(&mut self, source: Option<&str>) -> usize {
        if let Some(idx) = self
            .sources
            .iter()
            .position(|slot| slot.active_samples == 0)
        {
            assign_opt_str(&mut self.sources[idx].name, source);
            self.sources[idx].window_bytes = 0;
            self.sources[idx].saturated = false;
            return idx;
        }
        let idx = self.sources.len();
        self.sources.push(SourceSlot {
            name: source.map(ToOwned::to_owned),
            active_samples: 0,
            window_bytes: 0,
            saturated: false,
        });
        idx
    }

    fn add_slot_bytes(&mut self, source_idx: usize, delta_bytes: u64) {
        let slot = &mut self.sources[source_idx];
        match slot.window_bytes.checked_add(delta_bytes) {
            Some(sum) => slot.window_bytes = sum,
            None => {
                slot.window_bytes = u64::MAX;
                slot.saturated = true;
            }
        }
    }

    fn evict_oldest(&mut self) {
        let Some(evicted) = self.samples.pop_front() else {
            return;
        };
        let slot = &mut self.sources[evicted.source_idx];
        slot.active_samples = slot.active_samples.saturating_sub(1);
        if slot.active_samples == 0 {
            slot.window_bytes = 0;
            slot.saturated = false;
        } else if slot.saturated {
            let (recomputed, still_saturated) =
                self.samples.recompute_source_bytes(evicted.source_idx);
            let slot = &mut self.sources[evicted.source_idx];
            slot.window_bytes = recomputed;
            slot.saturated = still_saturated;
        } else {
            slot.window_bytes = slot.window_bytes.saturating_sub(evicted.bytes);
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        while let Some(front) = self.samples.front() {
            if now.saturating_duration_since(front.recorded_at) > self.active_window {
                self.evict_oldest();
            } else {
                break;
            }
        }
    }

    #[cfg(test)]
    #[must_use]
    const fn sample_len(&self) -> usize {
        self.samples.len()
    }

    #[cfg(test)]
    #[must_use]
    const fn sample_capacity(&self) -> usize {
        self.samples.capacity()
    }

    #[cfg(test)]
    #[must_use]
    fn source_slot_count(&self) -> usize {
        self.sources.len()
    }
}

fn assign_opt_str(target: &mut Option<String>, value: Option<&str>) {
    match (target, value) {
        (Some(buf), Some(src)) => {
            buf.clear();
            buf.push_str(src);
        }
        (slot @ None, Some(src)) => {
            *slot = Some(src.to_owned());
        }
        (slot, None) => {
            *slot = None;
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
    fn throttle_sanitizes_nan_delta_and_monotonic_regression() {
        let emitted = Arc::new(Mutex::new(Vec::<UpdateProgressSnapshot>::new()));
        let emitted_clone = Arc::clone(&emitted);
        let reporter = ThrottledProgressReporter::with_thresholds(
            Arc::new(move |snap| {
                emitted_clone.lock().unwrap().push(snap);
            }),
            Duration::from_millis(20),
            f32::NAN,
        );

        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(50);

        let mut nan_snap = UpdateProgressSnapshot::new(
            1,
            UpdateProgressPhase::Downloading,
            50,
            Some(100),
            1024,
            "downloading",
            None,
        );
        nan_snap.progress = Some(f32::NAN);
        assert!(reporter.report_at(nan_snap, t1));

        assert!(!reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Downloading,
                50,
                Some(100),
                1024,
                "downloading",
                None,
            ),
            t0,
        ));

        assert!(reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Verifying,
                50,
                Some(100),
                0,
                "verifying",
                None,
            ),
            t0,
        ));
        assert!(!reporter.report_at(
            UpdateProgressSnapshot::new(
                1,
                UpdateProgressPhase::Verifying,
                50,
                Some(100),
                0,
                "verifying",
                None,
            ),
            t1 + Duration::from_millis(5),
        ));

        let items = emitted.lock().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].progress, Some(0.5));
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
        assert_eq!(
            UpdateProgressSnapshot::compute_ratio(u64::MAX, Some(u64::MAX)),
            Some(1.0)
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
        let baseline = 50_000_000;
        let mut tracker = SessionSpeedTracker::with_baseline(t0, baseline);
        assert_eq!(tracker.session_baseline(), baseline);

        assert_eq!(
            tracker.record_at(baseline + 32_768, t0 + Duration::from_millis(1)),
            0
        );
        assert_eq!(
            tracker.record_at(baseline + 100_000, t0 + Duration::from_millis(50)),
            0
        );
        assert_eq!(
            tracker.record_at(baseline + 200_000, t0 + Duration::from_millis(200)),
            1_000_000
        );
        assert_eq!(
            tracker.record_at(baseline + 600_000, t0 + Duration::from_millis(400)),
            1_350_000
        );
    }

    #[test]
    fn session_speed_tracker_auto_locks_first_sample_baseline() {
        let t0 = Instant::now();
        let mut tracker = SessionSpeedTracker::new(t0);

        assert_eq!(tracker.record_at(10_000_000, t0), 0);
        assert_eq!(tracker.session_baseline(), 10_000_000);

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
        assert_eq!(
            tracker.record_at(500, t0 + Duration::from_millis(300)),
            5_000
        );
        assert_eq!(tracker.session_baseline(), 500);
        let next = tracker.record_at(1_500, t0 + Duration::from_millis(500));
        assert_eq!(next, 5_000);
    }

    #[test]
    fn session_speed_tracker_guards_nan_alpha_zero_window_clock_regression_and_overflow() {
        let t0 = Instant::now();
        let mut tracker = SessionSpeedTracker::with_config(t0, Some(0), Duration::ZERO, f64::NAN);

        assert_eq!(tracker.record_at(10_000, t0), 0);
        assert_eq!(
            tracker.record_at(100_000, t0 + Duration::from_secs(1)),
            100_000
        );
        assert_eq!(
            tracker.record_at(200_000, t0 + Duration::from_millis(500)),
            100_000
        );
        let saturated = tracker.record_at(u64::MAX, t0 + Duration::from_millis(1_100));
        assert!(saturated > 0);
    }

    #[test]
    fn dominant_source_tracker_debounces_switches_and_counts_direct_origin() {
        let t0 = Instant::now();
        let mut tracker = DominantSourceTracker::new();

        assert_eq!(
            tracker.record_at(Some("Mirror A"), 32_768, t0),
            (Some(String::from("Mirror A")), 1)
        );
        assert_eq!(
            tracker.record_at(None, 262_144, t0 + Duration::from_millis(100)),
            (Some(String::from("Mirror A")), 2)
        );
        assert_eq!(
            tracker.record_at(Some("Mirror B"), 65_536, t0 + Duration::from_millis(500)),
            (Some(String::from("Mirror A")), 3)
        );
        assert_eq!(
            tracker.record_at(None, 32_768, t0 + Duration::from_millis(1600)),
            (None, 3)
        );
        assert_eq!(
            tracker.record_at(None, 32_768, t0 + Duration::from_millis(6200)),
            (None, 1)
        );
    }

    #[test]
    fn dominant_source_tracker_bounds_ring_buffer_and_coalesces_alternating_sources() {
        let t0 = Instant::now();
        let mut tracker = DominantSourceTracker::with_windows_and_capacity(
            Duration::from_millis(500),
            Duration::from_secs(60),
            8,
        );

        for i in 0..200u64 {
            let ts = t0 + Duration::from_micros(i * 100);
            let src = if i % 2 == 0 {
                Some("Mirror A")
            } else {
                Some("Mirror B")
            };
            let _ = tracker.record_ref_at(src, 4096, ts);
        }
        assert_eq!(tracker.sample_len(), 2);
        assert_eq!(tracker.source_slot_count(), 2);

        for i in 0..100u64 {
            let name = format!("Mirror-{i}");
            let ts = t0 + Duration::from_millis(100 + i * 100);
            let _ = tracker.record_ref_at(Some(&name), 1024, ts);
        }
        assert!(tracker.sample_len() <= tracker.sample_capacity());
        assert_eq!(tracker.sample_capacity(), 8);
        assert!(tracker.source_slot_count() <= 8);
    }

    #[test]
    fn dominant_source_tracker_handles_u64_saturation_and_clock_regression() {
        let t0 = Instant::now();
        let mut tracker = DominantSourceTracker::with_windows_and_capacity(
            Duration::from_millis(100),
            Duration::from_secs(5),
            4,
        );

        assert_eq!(
            tracker.record_ref_at(Some("Mirror A"), u64::MAX - 10, t0),
            (Some("Mirror A"), 1)
        );
        assert_eq!(
            tracker.record_ref_at(Some("Mirror A"), 1_000, t0 + Duration::from_millis(100)),
            (Some("Mirror A"), 1)
        );
        assert_eq!(
            tracker.record_ref_at(Some("Mirror B"), 500, t0),
            (Some("Mirror A"), 2)
        );
        assert_eq!(
            tracker.record_ref_at(Some("Mirror B"), 2_000, t0 + Duration::from_secs(6)),
            (Some("Mirror B"), 1)
        );
    }
}
