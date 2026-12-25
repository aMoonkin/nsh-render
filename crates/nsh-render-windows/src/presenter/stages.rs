//! Per-stage timing of a composed Windows frame.
//!
//! The composed presenter does four things with every frame, and any of them
//! can stall the window thread: adopt the worker's pool on the window's device
//! (`OpenSharedResource1`), wait for and copy the produced slot, draw into the
//! composition surface, and present that surface. None of them was visible, so
//! a run could only report the whole interval and guess which stage owned its
//! tail.
//!
//! Each stage records its duration into a one-second diagnostic window, the
//! same shape `nsh-render-wgpu`'s pacing line uses: per-stage average and
//! worst case, rolled once a second, logged at `info`, and published as a
//! process-level snapshot. The snapshot is what a benchmark in the same
//! process reads for its CSV note — the Windows presenter's own stats, since
//! the shared `RenderStats` is the worker's and the presenter's numbers do
//! not travel back through it in a pushing run.
//!
//! A recording costs two `Instant::now()` calls; at a few hundred frames a
//! second that is microseconds, so the timing stays on unconditionally.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long one diagnostic window lasts.
const WINDOW: Duration = Duration::from_secs(1);

/// How many samples one stage keeps: more than a second of frames at any
/// refresh rate, and bounded so the ring never allocates.
const SAMPLE_CAPACITY: usize = 512;

/// One stage's running average, worst case and bounded sample ring within a
/// diagnostic window.
pub(crate) struct Phase {
    count: u64,
    total: Duration,
    max: Duration,
    samples: [u32; SAMPLE_CAPACITY],
    next: usize,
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
        self.samples[self.next] = elapsed.as_nanos().min(u128::from(u32::MAX)) as u32;
        self.next = (self.next + 1) % SAMPLE_CAPACITY;
        self.stored = (self.stored + 1).min(SAMPLE_CAPACITY);
    }

    /// The average, worst case and percentiles, in milliseconds.
    fn read(&self) -> StageTiming {
        let average = if self.count == 0 {
            0.0
        } else {
            self.total.as_secs_f64() * 1000.0 / self.count as f64
        };
        let mut sorted = self.samples;
        let samples = &mut sorted[..self.stored];
        samples.sort_unstable();
        StageTiming {
            average_ms: average,
            max_ms: self.max.as_secs_f64() * 1000.0,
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

/// One stage's average, worst-case and percentile duration over a
/// diagnostic second.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct StageTiming {
    /// The stage's mean duration in milliseconds.
    pub average_ms: f64,
    /// The stage's worst duration in milliseconds.
    pub max_ms: f64,
    /// The stage's median duration in milliseconds.
    pub p50_ms: f64,
    /// The stage's 95th percentile duration in milliseconds.
    pub p95_ms: f64,
    /// The stage's 99th percentile duration in milliseconds.
    pub p99_ms: f64,
}

/// The last completed diagnostic second's per-stage timings, plus the
/// presenter's cumulative skip counters.
///
/// A stage that did not run in the window (a pool adopted once, a resize, a
/// flush on the blocked path) reads as zero rather than as a missing sample:
/// the zero itself says the stage cost nothing that second.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct PresentStageStats {
    /// Frames the presenter attempted in the window.
    pub frames: u64,
    /// The window's measured length, in seconds.
    pub window_secs: f64,
    /// `OpenSharedResource1` on the worker's shared pool.
    pub adopt: StageTiming,
    /// The produced-fence check, the keyed-mutex wait, the copy into the
    /// window's snapshot, and the release signal.
    pub wait: StageTiming,
    /// `BeginDraw` through `EndDraw` and clearing the target: the D3D11 draw.
    pub draw: StageTiming,
    /// `IDXGISwapChain1::Present`: the composition commit.
    pub commit: StageTiming,
    /// Resolving the window's display scale (the `displayScale` prop when
    /// supplied, else `window_scale`'s `EnumWindows` fallback).
    pub scale: StageTiming,
    /// Making or resizing the composition swap chain and its target.
    pub resize: StageTiming,
    /// The immediate-context `Flush` on the compositor-blocked path.
    pub flush: StageTiming,
    /// The whole of `consume`, including device tracking and delivery
    /// handling. It contains [`Self::adopt`] and [`Self::wait`]; the gap
    /// between them is what the rest of the take costs.
    pub consume: StageTiming,
    /// The whole `present` call, including every stage above.
    pub frame: StageTiming,
    /// Cumulative frames the presenter took but did not show.
    pub present_skipped: u64,
    /// Of those, the producer fence was not complete.
    pub present_skipped_not_ready: u64,
    /// Of those, the compositor had no frame-latency token.
    pub present_skipped_compositor: u64,
}

impl PresentStageStats {
    /// The CSV note fragment this snapshot contributes: `;`-separated, no
    /// commas (the rule CONTRACT.md states for a benchmark row's `note`), with each stage as its
    /// average/worst case in milliseconds and the skip counters as
    /// `total/not-ready/compositor`.
    pub fn note(&self) -> String {
        let stage = |name: &str, timing: StageTiming| {
            format!("{name}={:.2}/{:.2}", timing.average_ms, timing.max_ms)
        };
        format!(
            "{};{};{};{};{};{};{};{};{};win_window_s={:.2};win_frames={};\
             win_skipped={}/{}/{}",
            stage("win_adopt", self.adopt),
            stage("win_wait", self.wait),
            stage("win_draw", self.draw),
            stage("win_commit", self.commit),
            stage("win_scale", self.scale),
            stage("win_resize", self.resize),
            stage("win_flush", self.flush),
            stage("win_consume", self.consume),
            stage("win_frame", self.frame),
            self.window_secs,
            self.frames,
            self.present_skipped,
            self.present_skipped_not_ready,
            self.present_skipped_compositor,
        )
    }
}

/// The per-frame record `PresenterState` carries.
#[derive(Default)]
pub(crate) struct Stages {
    /// When the current diagnostic window opened; `None` until the first
    /// frame.
    started: Option<Instant>,
    pub(crate) adopt: Phase,
    pub(crate) wait: Phase,
    pub(crate) draw: Phase,
    pub(crate) commit: Phase,
    pub(crate) scale: Phase,
    pub(crate) resize: Phase,
    pub(crate) flush: Phase,
    pub(crate) consume: Phase,
    pub(crate) frame: Phase,
}

impl Stages {
    /// Rolls the diagnostic window if a second passed, publishing and logging
    /// the completed one. Returns the snapshot when it rolled.
    ///
    /// The skip counters are cumulative and live in `PresenterState`, so the
    /// caller passes them at roll time; the snapshot carries their value at
    /// the end of the window it describes.
    pub(crate) fn roll(&mut self, skipped: (u64, u64, u64)) -> Option<PresentStageStats> {
        let now = Instant::now();
        let Some(started) = self.started else {
            self.started = Some(now);
            return None;
        };
        let elapsed = now.saturating_duration_since(started);
        if elapsed < WINDOW {
            return None;
        }
        let stats = PresentStageStats {
            frames: self.frame.count,
            window_secs: elapsed.as_secs_f64(),
            adopt: self.adopt.read(),
            wait: self.wait.read(),
            draw: self.draw.read(),
            commit: self.commit.read(),
            scale: self.scale.read(),
            resize: self.resize.read(),
            flush: self.flush.read(),
            consume: self.consume.read(),
            frame: self.frame.read(),
            present_skipped: skipped.0,
            present_skipped_not_ready: skipped.1,
            present_skipped_compositor: skipped.2,
        };
        log_window(&stats);
        let mut latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
        *latest = Some(stats);
        drop(latest);
        *self = Stages {
            started: Some(now),
            ..Stages::default()
        };
        Some(stats)
    }
}

/// The process's last completed window: what a benchmark in this process
/// reads, since the presenter's numbers do not travel back through the
/// worker's `RenderStats` in a pushing run.
static LATEST: Mutex<Option<PresentStageStats>> = Mutex::new(None);

/// The last completed diagnostic second's per-stage timings, or `None` before
/// the first second of composed frames.
pub fn present_stage_stats() -> Option<PresentStageStats> {
    *LATEST.lock().unwrap_or_else(|e| e.into_inner())
}

/// The last completed window as the CSV note fragment (see
/// [`PresentStageStats::note`]), or `None` before the first second.
pub fn present_stage_note() -> Option<String> {
    present_stage_stats().map(|stats| stats.note())
}

/// Logs one completed window at `info`: one line per second per viewport, so
/// a run's `host.log` says which stage owns the tail.
fn log_window(stats: &PresentStageStats) {
    let (adopt, wait, draw, commit) = (stats.adopt, stats.wait, stats.draw, stats.commit);
    let (scale, resize, flush) = (stats.scale, stats.resize, stats.flush);
    let (consume, frame) = (stats.consume, stats.frame);
    log::info!(
        "nsh-render-windows: present stages over {:.2} s, {} frames; ms avg/max: \
         adopt {:.2}/{:.2}, wait {:.2}/{:.2}, draw {:.2}/{:.2}, commit {:.2}/{:.2}, \
         scale {:.2}/{:.2}, resize {:.2}/{:.2}, flush {:.2}/{:.2}, \
         consume {:.2}/{:.2}, frame {:.2}/{:.2}; skipped {} ({} not ready, {} compositor)",
        stats.window_secs,
        stats.frames,
        adopt.average_ms,
        adopt.max_ms,
        wait.average_ms,
        wait.max_ms,
        draw.average_ms,
        draw.max_ms,
        commit.average_ms,
        commit.max_ms,
        scale.average_ms,
        scale.max_ms,
        resize.average_ms,
        resize.max_ms,
        flush.average_ms,
        flush.max_ms,
        consume.average_ms,
        consume.max_ms,
        frame.average_ms,
        frame.max_ms,
        stats.present_skipped,
        stats.present_skipped_not_ready,
        stats.present_skipped_compositor,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phase_reports_the_average_the_worst_case_and_percentiles() {
        let mut phase = Phase::default();
        for ms in 1..=100 {
            phase.record(Duration::from_millis(ms));
        }
        let timing = phase.read();
        assert!((timing.average_ms - 50.5).abs() < 1e-9);
        assert!((timing.max_ms - 100.0).abs() < 1e-9);
        assert!((timing.p50_ms - 50.0).abs() < 1e-9);
        assert!((timing.p95_ms - 95.0).abs() < 1e-9);
        assert!((timing.p99_ms - 99.0).abs() < 1e-9);
    }

    #[test]
    fn the_stage_sample_ring_stays_bounded() {
        let mut phase = Phase::default();
        for _ in 0..(SAMPLE_CAPACITY * 2) {
            phase.record(Duration::from_millis(2));
        }
        assert_eq!(phase.stored, SAMPLE_CAPACITY);
        assert!((phase.read().p95_ms - 2.0).abs() < 1e-9);
    }

    #[test]
    fn a_window_does_not_roll_before_a_second_and_rolls_with_its_stages() {
        let mut stages = Stages::default();
        // The first call only opens the window.
        assert!(stages.roll((0, 0, 0)).is_none());
        stages.adopt.record(Duration::from_micros(100));
        stages.frame.record(Duration::from_millis(2));
        // A second has not passed, so nothing rolls yet.
        assert!(stages.roll((0, 0, 0)).is_none());
        // Rewind the window by hand: the roll must consume what it has.
        stages.started = Some(Instant::now() - Duration::from_millis(1_100));
        let stats = stages
            .roll((5, 4, 1))
            .expect("a window older than a second rolls");
        assert_eq!(stats.frames, 1);
        assert!((stats.adopt.average_ms - 0.1).abs() < 1e-6);
        assert!((stats.frame.max_ms - 2.0).abs() < 1e-6);
        assert_eq!(
            (
                stats.present_skipped,
                stats.present_skipped_not_ready,
                stats.present_skipped_compositor
            ),
            (5, 4, 1)
        );
        assert_eq!(
            stats.note().matches(';').count(),
            11,
            "no commas, twelve tokens"
        );
    }
}
