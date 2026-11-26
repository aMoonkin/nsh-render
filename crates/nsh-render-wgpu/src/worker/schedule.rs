//! The worker's render schedule: what is dirty, what tick is owed, and the
//! stall/rate bookkeeping that decides when the next frame is due.

use std::time::Instant;

use super::Worker;

/// The per-generation render schedule state.
pub(crate) struct RenderSchedule {
    /// A frame is due.
    pub(crate) dirty: bool,
    /// The latest tick's timestamp, waiting to render on this turn, with
    /// the time the domain queued it.
    pub(crate) pending_tick: Option<(f64, Instant)>,
    /// When the last tick was received (the stall valve's clock).
    pub(crate) last_tick_at: Instant,
    /// The last tick's platform timestamp (the valve's synthetic `now`
    /// base).
    pub(crate) last_tick_now: f64,
    /// The tick time of the last render, for the frame-rate cap.
    pub(crate) last_render_now: Option<f64>,
    /// The effective-rate window: the tick time it started at and the
    /// frames rendered since.
    pub(crate) rate_start: Option<f64>,
    pub(crate) rate_frames: u32,
    /// The stall valve fired and logged; reset by the next real tick.
    pub(crate) stalled: bool,
    /// A tick's render was owed but every target slot was busy: the tick
    /// stays pending and is retried on the completion poll's cadence, so a
    /// slot freed mid-vsync is picked up at once instead of at the next
    /// tick. Cleared by the render that lands, by a hide, and on restart.
    pub(crate) busy_deferred: bool,
}

impl RenderSchedule {
    /// A fresh worker: dirty, no tick yet, and its stall clock started now.
    pub(crate) fn new() -> Self {
        Self {
            dirty: true,
            pending_tick: None,
            last_tick_at: Instant::now(),
            last_tick_now: 0.0,
            last_render_now: None,
            rate_start: None,
            rate_frames: 0,
            stalled: false,
            busy_deferred: false,
        }
    }
}

impl<S> Worker<S> {
    /// Whether a busy-skipped tick's render is still owed: retried on the
    /// completion poll's cadence, but only while the viewport can show it
    /// — a hidden or zero-sized viewport sleeps instead of polling.
    pub(crate) fn retry_due(&self) -> bool {
        self.schedule.busy_deferred && self.control.visible() && !self.control.size().is_empty()
    }

    /// How long a due render waits for a tick before the stall valve
    /// opens: long enough never to fire between the ticks a healthy clock
    /// sends — a capped clock ticks slower — and short enough to unwedge a
    /// stalled one.
    pub(crate) fn stall_after(&self) -> std::time::Duration {
        match self.effective_frame_rate() {
            Some(rate) => {
                std::time::Duration::from_secs_f64(2.0 / f64::from(rate)).max(super::STALL_AFTER)
            }
            None => super::STALL_AFTER,
        }
    }

    /// The stall valve: a render was due but no tick arrived for
    /// `stall_after` — the display link never fired. Render anyway and log
    /// once per stall, so a dead clock cannot wedge the viewport. The
    /// valve re-arms itself: a continuous worker on a dead clock renders
    /// at the valve's pace instead of spinning.
    pub(crate) fn stalled_tick(&mut self) {
        if !self.schedule.stalled {
            log::warn!(
                "render worker of domain {} received no tick for {:?} with a frame due; rendering anyway (the platform clock stalled?)",
                self.domain.id(),
                self.stall_after(),
            );
            self.schedule.stalled = true;
        }
        let now = self.clock_now();
        self.schedule.last_tick_at = Instant::now();
        self.schedule.pending_tick = Some((now, Instant::now()));
    }

    /// The clock's time now: the last tick's timestamp advanced by the
    /// wall time since it arrived (used only when no tick is arriving).
    pub(crate) fn clock_now(&self) -> f64 {
        self.schedule.last_tick_now + self.schedule.last_tick_at.elapsed().as_secs_f64()
    }

    /// The viewport's effective frame-rate cap: its own `frameRate` prop,
    /// else the domain-level fallback.
    pub(crate) fn effective_frame_rate(&self) -> Option<u32> {
        self.control.frame_rate().or(self.options.frame_rate)
    }
}
