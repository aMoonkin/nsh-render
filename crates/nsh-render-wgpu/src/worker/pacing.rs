//! The per-second diagnostic window: phase timings and the pacing log line.

use std::time::{Duration, Instant};

use nsh_render_core::{PresentMode, RenderStats};

use super::Worker;

/// How many samples one phase keeps. At 120 Hz a one-second window holds
/// 120 samples, so the ring never truncates a healthy run; a pathological
/// burst keeps its most recent 512 samples instead of growing.
const SAMPLE_CAPACITY: usize = 512;

/// One phase's average, worst case and percentiles over a diagnostic
/// window, in milliseconds.
#[derive(Clone, Copy, Default)]
pub(crate) struct PhaseSummary {
    pub(crate) average_ms: f64,
    pub(crate) max_ms: f64,
    pub(crate) p50_ms: f64,
    pub(crate) p95_ms: f64,
    pub(crate) p99_ms: f64,
}

/// One pacing phase's running average, worst case and bounded sample ring
/// within a diagnostic second. Recording is O(1) and never allocates.
pub(crate) struct Phase {
    pub(crate) count: u64,
    total: Duration,
    max: Duration,
    samples: [u32; SAMPLE_CAPACITY],
    /// The next ring slot to write.
    next: usize,
    /// How many ring slots hold a sample.
    stored: usize,
}

impl Default for Phase {
    fn default() -> Self {
        Self {
            count: 0,
            total: Duration::ZERO,
            max: Duration::ZERO,
            samples: [0; SAMPLE_CAPACITY],
            next: 0,
            stored: 0,
        }
    }
}

impl Phase {
    pub(crate) fn record(&mut self, elapsed: Duration) {
        self.count += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
        // Nanoseconds in a `u32` cover every sample up to ~4.3 s; a phase
        // slower than that is already a bug, and saturating keeps the ring
        // allocation-free.
        self.samples[self.next] = elapsed.as_nanos().min(u128::from(u32::MAX)) as u32;
        self.next = (self.next + 1) % SAMPLE_CAPACITY;
        self.stored = (self.stored + 1).min(SAMPLE_CAPACITY);
    }

    /// The average, worst case and percentiles, in milliseconds.
    pub(crate) fn summary(&self) -> PhaseSummary {
        let average_ms = if self.count == 0 {
            0.0
        } else {
            self.total.as_secs_f64() * 1000.0 / self.count as f64
        };
        let max_ms = self.max.as_secs_f64() * 1000.0;
        // Copy the ring onto the stack and sort it: no heap allocation on
        // the roll, and the ring itself stays intact until `mem::take`
        // consumes the window.
        let mut sorted = self.samples;
        let samples = &mut sorted[..self.stored];
        samples.sort_unstable();
        PhaseSummary {
            average_ms,
            max_ms,
            p50_ms: percentile_ms(samples, 0.50),
            p95_ms: percentile_ms(samples, 0.95),
            p99_ms: percentile_ms(samples, 0.99),
        }
    }
}

/// The nearest-rank percentile of an ascending sample slice, in
/// milliseconds.
fn percentile_ms(samples: &[u32], percentile: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let rank = (percentile * samples.len() as f64).ceil() as usize;
    let index = rank.clamp(1, samples.len()) - 1;
    f64::from(samples[index]) / 1_000_000.0
}

/// The per-second diagnostic window behind the pacing log line: what
/// blocked the busy ticks and where the time goes from a tick being queued
/// to its slot being reusable. The counters themselves live only in
/// `RenderStats`; the window remembers the snapshot it opened at and logs
/// the deltas on close.
#[derive(Default)]
pub(crate) struct PacingWindow {
    pub(crate) started: Option<Instant>,
    /// The worker's `RenderStats` when this window opened.
    baseline: RenderStats,
    /// The domain's dropped-tick count when this window opened.
    dropped_ticks: u64,
    /// Slot visits at busy ticks: still in flight.
    pub(crate) busy_in_flight: u64,
    /// Slot visits at busy ticks: excluded as the one on screen.
    pub(crate) busy_shown: u64,
    /// Slot visits at busy ticks: the display side reports it in use.
    pub(crate) busy_in_use: u64,
    /// Draining the update queue through `scene.update`.
    pub(crate) update: Phase,
    /// `scene.render` to `encoder.finish()` (the CPU encode).
    pub(crate) encode: Phase,
    /// Tick queued → its render started.
    pub(crate) tick_to_render: Phase,
    /// Submit → the GPU completion callback.
    pub(crate) submit_to_callback: Phase,
    /// Callback → the worker collecting it (the completion poll's quantum).
    pub(crate) callback_to_collect: Phase,
    /// Collect → presentation returned (the main-queue hop).
    pub(crate) collect_to_present: Phase,
    /// Submit → presentation returned: the whole presentation span,
    /// measured directly so its worst case is real, not a sum of the
    /// segments' averages.
    pub(crate) present: Phase,
    /// Present → the slot picked again for a new frame: the display-side
    /// retention (including the frame's tenure on screen) plus any idle
    /// time the pool did not wait on the slot. This is what throttles the
    /// pool when every slot is busy.
    pub(crate) present_to_free: Phase,
    /// Submit → the slot picked again (the whole slot cycle).
    pub(crate) cycle: Phase,
    /// The adapter's timestamped GPU frame time, when it grants timestamps.
    pub(crate) gpu: Phase,
}

/// The `RenderStats` fields the pacing line reports, as deltas over one
/// window.
struct WindowDeltas {
    ticks: u64,
    rendered: u64,
    displayed: u64,
    skipped_invisible: u64,
    skipped_capped: u64,
    skipped_busy: u64,
}

impl WindowDeltas {
    fn between(now: RenderStats, before: RenderStats) -> Self {
        Self {
            ticks: now.ticks.saturating_sub(before.ticks),
            rendered: now.rendered.saturating_sub(before.rendered),
            displayed: now.displayed.saturating_sub(before.displayed),
            skipped_invisible: now
                .skipped_invisible
                .saturating_sub(before.skipped_invisible),
            skipped_capped: now.skipped_capped.saturating_sub(before.skipped_capped),
            skipped_busy: now.skipped_busy.saturating_sub(before.skipped_busy),
        }
    }

    fn is_idle(&self) -> bool {
        self.ticks == 0 && self.rendered == 0 && self.displayed == 0
    }
}

/// The last completed diagnostic second's phase timings as (average, max)
/// pairs in milliseconds. The per-frame stats carry this snapshot, so they
/// describe the same window the pacing log reports: a frame emitted
/// mid-window reports the previous full second, and a window without
/// renders reads as zero (as the measured rate decays to zero).
#[derive(Default, Clone, Copy)]
pub(crate) struct Timings {
    /// Draining the update queue through `scene.update`.
    pub(crate) update: (f64, f64),
    /// `scene.render` to `encoder.finish()`.
    pub(crate) encode: (f64, f64),
    /// The 95th percentile of the encode window.
    pub(crate) encode_p95: f64,
    /// The adapter's GPU frame time, when it grants timestamp queries.
    pub(crate) gpu: (f64, f64),
    /// The 95th percentile of the GPU window.
    pub(crate) gpu_p95: f64,
    /// Submit → the presenter returned.
    pub(crate) present: (f64, f64),
    /// The 95th percentile of the presentation window.
    pub(crate) present_p95: f64,
    /// Submit → the slot picked again (the whole slot cycle).
    pub(crate) cycle: (f64, f64),
}

impl<S> Worker<S> {
    /// Logs the last diagnostic second's pacing counters and phase timings
    /// and opens a fresh window; silent while nothing ticked or rendered.
    /// One `info` line per worker per second, so it shows at `-v` and is
    /// otherwise free. The timings snapshot the stats carry is taken here,
    /// from the same consumed window, so the log and the stats always
    /// describe the same second.
    pub(crate) fn log_pacing(&mut self) {
        let now = Instant::now();
        let Some(started) = self.pacing.started else {
            self.pacing.started = Some(now);
            self.pacing.baseline = self.stats;
            self.pacing.dropped_ticks = self.domain.dropped_ticks();
            return;
        };
        if now.duration_since(started) < Duration::from_secs(1) {
            return;
        }
        let window = std::mem::take(&mut self.pacing);
        let deltas = WindowDeltas::between(self.stats, window.baseline);
        let dropped_ticks = self
            .domain
            .dropped_ticks()
            .saturating_sub(window.dropped_ticks);
        // A consumed window replaces the snapshot even when it was idle:
        // a second without renders zeroes the timings, as the measured
        // rate decays to zero.
        let update_summary = window.update.summary();
        let encode_summary = window.encode.summary();
        let gpu_summary = window.gpu.summary();
        let present_summary = window.present.summary();
        let cycle_summary = window.cycle.summary();
        self.timings = Timings {
            update: (update_summary.average_ms, update_summary.max_ms),
            encode: (encode_summary.average_ms, encode_summary.max_ms),
            encode_p95: encode_summary.p95_ms,
            gpu: (gpu_summary.average_ms, gpu_summary.max_ms),
            gpu_p95: gpu_summary.p95_ms,
            present: (present_summary.average_ms, present_summary.max_ms),
            present_p95: present_summary.p95_ms,
            cycle: (cycle_summary.average_ms, cycle_summary.max_ms),
        };
        if deltas.is_idle() {
            return;
        }
        let facts = self
            .generation
            .as_ref()
            .map(super::generation::DeviceGeneration::facts);
        let (update, update_max) = (self.timings.update.0, self.timings.update.1);
        let (encode, encode_max) = (self.timings.encode.0, self.timings.encode.1);
        let encode_p95 = self.timings.encode_p95;
        let (gpu, gpu_max) = self.timings.gpu;
        let gpu_p95 = self.timings.gpu_p95;
        let (present, present_max) = (self.timings.present.0, self.timings.present.1);
        let present_p95 = self.timings.present_p95;
        let tick_to_render = window.tick_to_render.summary();
        let submit_to_callback = window.submit_to_callback.summary();
        let callback_to_collect = window.callback_to_collect.summary();
        let collect_to_present = window.collect_to_present.summary();
        let present_to_free = window.present_to_free.summary();
        let (cycle, cycle_max) = (self.timings.cycle.0, self.timings.cycle.1);
        log::info!(
            "render worker {} of domain {} pacing: {}x{}, {} ticks, {} rendered, {} displayed, \
            {} full-channel ticks dropped; \
            presenter {:?}, pool {} slots, {} in flight; \
            skips {} invisible, {} capped, {} busy (slots: {} in flight, {} shown, {} in use); \
            ms avg (max, p95, n): update {update:.2} ({update_max:.2}, {update_p95:.2}), \
            encode {encode:.2} ({encode_max:.2}, p50 {encode_p50:.2}, p95 {encode_p95:.2}, p99 {encode_p99:.2}), \
            gpu {gpu:.2} ({gpu_max:.2}, p50 {gpu_p50:.2}, p95 {gpu_p95:.2}, p99 {gpu_p99:.2}), \
            tick→render {tick_to_render:.2} ({tick_to_render_max:.2}, {tick_to_render_p95:.2}), \
            submit→done {submit_to_callback:.2} ({submit_to_callback_max:.2}, {submit_to_callback_p95:.2}), \
            done→collect {callback_to_collect:.2} ({callback_to_collect_max:.2}, {callback_to_collect_p95:.2}), \
            collect→present {collect_to_present:.2} ({collect_to_present_max:.2}, {collect_to_present_p95:.2}), \
            present {present:.2} ({present_max:.2}, {present_p95:.2}), \
            present→free {present_to_free:.2} ({present_to_free_max:.2}, {present_to_free_p95:.2}, {}), \
            submit→free {cycle:.2} ({cycle_max:.2}, {})",
            self.id,
            self.domain.id(),
            self.control.size().width,
            self.control.size().height,
            deltas.ticks,
            deltas.rendered,
            deltas.displayed,
            dropped_ticks,
            facts.map_or(PresentMode::default(), |facts| facts.present_mode),
            facts.map_or(0, |facts| facts.pool_slots),
            facts.map_or(0, |facts| facts.pool_in_flight),
            deltas.skipped_invisible,
            deltas.skipped_capped,
            deltas.skipped_busy,
            window.busy_in_flight,
            window.busy_shown,
            window.busy_in_use,
            window.present_to_free.count,
            window.cycle.count,
            update_p95 = update_summary.p95_ms,
            encode_p50 = encode_summary.p50_ms,
            encode_p99 = encode_summary.p99_ms,
            gpu_p50 = gpu_summary.p50_ms,
            gpu_p99 = gpu_summary.p99_ms,
            tick_to_render = tick_to_render.average_ms,
            tick_to_render_max = tick_to_render.max_ms,
            tick_to_render_p95 = tick_to_render.p95_ms,
            submit_to_callback = submit_to_callback.average_ms,
            submit_to_callback_max = submit_to_callback.max_ms,
            submit_to_callback_p95 = submit_to_callback.p95_ms,
            callback_to_collect = callback_to_collect.average_ms,
            callback_to_collect_max = callback_to_collect.max_ms,
            callback_to_collect_p95 = callback_to_collect.p95_ms,
            collect_to_present = collect_to_present.average_ms,
            collect_to_present_max = collect_to_present.max_ms,
            collect_to_present_p95 = collect_to_present.p95_ms,
            present_to_free = present_to_free.average_ms,
            present_to_free_max = present_to_free.max_ms,
            present_to_free_p95 = present_to_free.p95_ms,
        );
        if let Some(generation) = self.generation.as_ref() {
            let named = generation.profiler.last_named();
            if generation.profiler.enabled() && !named.is_empty() {
                let passes = named
                    .iter()
                    .map(|timing| format!("{} {:.2}", timing.label(), timing.ms))
                    .collect::<Vec<_>>()
                    .join(", ");
                log::info!(
                    "render worker {} of domain {} gpu passes (ms): {passes}",
                    self.id,
                    self.domain.id(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bounded_ring_reports_nearest_rank_percentiles() {
        let mut phase = Phase::default();
        for ms in 1..=100 {
            phase.record(Duration::from_millis(ms));
        }
        let summary = phase.summary();
        assert!((summary.average_ms - 50.5).abs() < 1e-9);
        assert!((summary.max_ms - 100.0).abs() < 1e-9);
        assert!((summary.p50_ms - 50.0).abs() < 1e-9);
        assert!((summary.p95_ms - 95.0).abs() < 1e-9);
        assert!((summary.p99_ms - 99.0).abs() < 1e-9);
    }

    #[test]
    fn the_sample_ring_stays_bounded() {
        let mut phase = Phase::default();
        for _ in 0..(SAMPLE_CAPACITY * 2) {
            phase.record(Duration::from_millis(2));
        }
        assert_eq!(phase.stored, SAMPLE_CAPACITY);
        assert_eq!(phase.count as usize, SAMPLE_CAPACITY * 2);
        assert!((phase.summary().p95_ms - 2.0).abs() < 1e-9);
    }
}
