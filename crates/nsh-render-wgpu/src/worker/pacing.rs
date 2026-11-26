//! The per-second diagnostic window: phase timings and the pacing log line.

use std::time::{Duration, Instant};

use nsh_render_core::{PresentMode, RenderStats};

use super::Worker;

/// One pacing phase's running average and worst case within a diagnostic
/// second.
#[derive(Default)]
pub(crate) struct Phase {
    pub(crate) count: u64,
    total: Duration,
    max: Duration,
}

impl Phase {
    pub(crate) fn record(&mut self, elapsed: Duration) {
        self.count += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
    }

    /// The average and the worst case, in milliseconds.
    pub(crate) fn read(&self) -> (f64, f64) {
        let average = if self.count == 0 {
            0.0
        } else {
            self.total.as_secs_f64() * 1000.0 / self.count as f64
        };
        (average, self.max.as_secs_f64() * 1000.0)
    }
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
    /// Submit → the presenter returned.
    pub(crate) present: (f64, f64),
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
        self.timings = Timings {
            update: window.update.read(),
            encode: window.encode.read(),
            present: window.present.read(),
            cycle: window.cycle.read(),
        };
        if deltas.is_idle() {
            return;
        }
        let facts = self
            .generation
            .as_ref()
            .map(|generation| generation.pool.facts());
        let (update, update_max) = (self.timings.update.0, self.timings.update.1);
        let (encode, encode_max) = (self.timings.encode.0, self.timings.encode.1);
        let (present, present_max) = (self.timings.present.0, self.timings.present.1);
        let (tick_to_render, tick_to_render_max) = window.tick_to_render.read();
        let (submit_to_callback, submit_to_callback_max) = window.submit_to_callback.read();
        let (callback_to_collect, callback_to_collect_max) = window.callback_to_collect.read();
        let (collect_to_present, collect_to_present_max) = window.collect_to_present.read();
        let (present_to_free, present_to_free_max) = window.present_to_free.read();
        let (cycle, cycle_max) = (self.timings.cycle.0, self.timings.cycle.1);
        log::info!(
            "render worker {} of domain {} pacing: {}x{}, {} ticks, {} rendered, {} displayed, \
            {} full-channel ticks dropped; \
            presenter {:?}, pool {} slots, {} in flight; \
            skips {} invisible, {} capped, {} busy (slots: {} in flight, {} shown, {} in use); \
            ms avg (max, n): update {update:.2} ({update_max:.2}), \
            encode {encode:.2} ({encode_max:.2}), \
            tick→render {tick_to_render:.2} ({tick_to_render_max:.2}), \
            submit→done {submit_to_callback:.2} ({submit_to_callback_max:.2}), \
            done→collect {callback_to_collect:.2} ({callback_to_collect_max:.2}), \
            collect→present {collect_to_present:.2} ({collect_to_present_max:.2}), \
            present {present:.2} ({present_max:.2}), \
            present→free {present_to_free:.2} ({present_to_free_max:.2}, {}), \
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
        );
    }
}
