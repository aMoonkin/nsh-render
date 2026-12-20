//! The viewport control state shared by the handle, the worker and the
//! domain's clock.
//!
//! Visibility, continuous mode, the frame-rate cap, the target size and the
//! scale factor are state, not messages: the application writes them through
//! the handle, and the worker and the clock read the same values. A control
//! change is therefore never lost to a full update channel, and there is no
//! second copy to drift.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use nsh_render_core::PhysicalSize;

pub(crate) struct ViewportControl {
    visible: AtomicBool,
    continuous: AtomicBool,
    /// The frame-rate cap in frames per second; 0 is `None` (uncapped).
    frame_rate: AtomicU32,
    size: Mutex<PhysicalSize>,
    /// The logical-to-physical scale, as `f32` bits. The host passes the
    /// effective factor (`display_scale × render_scale`).
    scale_factor: AtomicU32,
    /// The render scale alone, as `f32` bits, for statistics.
    render_scale: AtomicU32,
    /// A control change (an update, a resize, a scale change, a reset, a
    /// switch to continuous) asked for a frame. The worker consumes it into
    /// its dirty state; until it does, the view counts as needing a tick,
    /// so a paused clock resumes for the change. It is state, not a
    /// message, so a full update channel cannot lose it.
    dirty_request: AtomicBool,
    /// A reset that could not enter the update channel because it was full.
    /// The worker applies it at the next turn, before draining the channel,
    /// so the reset is neither lost nor able to block the caller.
    reset_request: AtomicBool,
    /// Incremented by each control-plane reset. An update carries the epoch
    /// it was sent under; the worker drops the ones an applied reset
    /// supersedes, so a full channel's stale updates cannot reapply.
    reset_epoch: AtomicU64,
    /// The worker's own demand: dirty, continuous, a busy-deferred retry or
    /// a pending readback. Published after every turn so the domain clock
    /// can stop ticking this worker while it has nothing to do. It starts
    /// `true`: a fresh worker owes its first frame.
    worker_needs_tick: AtomicBool,
    /// The host presenter rejected a DMA-BUF frame (Linux): the worker
    /// rebuilds its target pool on the CPU-readback plan for this view.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    dmabuf_unsupported: AtomicBool,
}

impl ViewportControl {
    /// The state a fresh viewport starts with: visible, on-demand, uncapped,
    /// one pixel big at scale 1.
    pub(crate) fn new() -> Self {
        Self {
            visible: AtomicBool::new(true),
            continuous: AtomicBool::new(false),
            frame_rate: AtomicU32::new(0),
            size: Mutex::new(PhysicalSize::new(1, 1)),
            scale_factor: AtomicU32::new(1.0_f32.to_bits()),
            render_scale: AtomicU32::new(1.0_f32.to_bits()),
            dirty_request: AtomicBool::new(false),
            reset_request: AtomicBool::new(false),
            reset_epoch: AtomicU64::new(0),
            worker_needs_tick: AtomicBool::new(true),
            dmabuf_unsupported: AtomicBool::new(false),
        }
    }

    pub(crate) fn visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    pub(crate) fn continuous(&self) -> bool {
        self.continuous.load(Ordering::Acquire)
    }

    pub(crate) fn set_continuous(&self, continuous: bool) {
        self.continuous.store(continuous, Ordering::Release);
    }

    pub(crate) fn frame_rate(&self) -> Option<u32> {
        match self.frame_rate.load(Ordering::Acquire) {
            0 => None,
            rate => Some(rate),
        }
    }

    pub(crate) fn set_frame_rate(&self, frame_rate: Option<u32>) {
        self.frame_rate
            .store(frame_rate.unwrap_or(0), Ordering::Release);
    }

    pub(crate) fn size(&self) -> PhysicalSize {
        *self.size.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets the target extent; returns whether it changed. An unchanged
    /// layout pass must not mark a clean viewport dirty.
    pub(crate) fn set_size(&self, size: PhysicalSize) -> bool {
        let mut current = self.size.lock().unwrap_or_else(|e| e.into_inner());
        if *current == size {
            return false;
        }
        *current = size;
        true
    }

    pub(crate) fn scale_factor(&self) -> f32 {
        f32::from_bits(self.scale_factor.load(Ordering::Relaxed))
    }

    /// Sets the scale factor; returns whether it changed. An unchanged
    /// layout pass must not mark a clean viewport dirty.
    pub(crate) fn set_scale_factor(&self, scale_factor: f32) -> bool {
        let bits = scale_factor.to_bits();
        self.scale_factor.swap(bits, Ordering::Relaxed) != bits
    }

    pub(crate) fn render_scale(&self) -> f32 {
        f32::from_bits(self.render_scale.load(Ordering::Relaxed))
    }

    pub(crate) fn set_render_scale(&self, render_scale: f32) -> bool {
        let bits = render_scale.to_bits();
        self.render_scale.swap(bits, Ordering::Relaxed) != bits
    }

    /// Marks a frame due: the next worker turn renders, even if the source
    /// was clean until now. Concurrent requests collapse into one.
    pub(crate) fn request_dirty(&self) {
        self.dirty_request.store(true, Ordering::Release);
    }

    /// Takes the pending dirty request, if any: the worker applies it to
    /// its own dirty state.
    pub(crate) fn take_dirty_request(&self) -> bool {
        self.dirty_request.swap(false, Ordering::AcqRel)
    }

    /// Queues a reset on the control plane: the update channel was full,
    /// and the worker applies the reset at the next turn instead. The
    /// epoch advances, so updates already queued in the channel are
    /// recognizably stale when the worker drains them.
    pub(crate) fn request_reset(&self) {
        self.reset_epoch.fetch_add(1, Ordering::AcqRel);
        self.reset_request.store(true, Ordering::Release);
    }

    /// Takes the pending control-plane reset, if any, returning the epoch
    /// it was requested at.
    pub(crate) fn take_reset_request(&self) -> Option<u64> {
        if self.reset_request.swap(false, Ordering::AcqRel) {
            Some(self.reset_epoch.load(Ordering::Acquire))
        } else {
            None
        }
    }

    /// The current reset epoch: an update stamps itself with it when sent.
    pub(crate) fn reset_epoch(&self) -> u64 {
        self.reset_epoch.load(Ordering::Acquire)
    }

    /// Whether a tick would currently produce work: the viewport is
    /// visible and either the worker has demand of its own, the application
    /// asked for a frame, or continuous mode is on.
    pub(crate) fn needs_tick(&self) -> bool {
        self.visible()
            && (self.continuous()
                || self.dirty_request.load(Ordering::Acquire)
                || self.worker_needs_tick.load(Ordering::Acquire))
    }

    /// Publishes the worker's own demand; returns `true` when the view went
    /// from not needing ticks to needing them (the moment to wake a paused
    /// platform clock).
    pub(crate) fn set_worker_needs_tick(&self, needs: bool) -> bool {
        !self.worker_needs_tick.swap(needs, Ordering::AcqRel) && needs
    }

    /// Records that the host presenter cannot import DMA-BUF frames; the
    /// worker falls back to the CPU-readback pool on its next turn.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn reject_dmabuf(&self) {
        self.dmabuf_unsupported.store(true, Ordering::Release);
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn dmabuf_unsupported(&self) -> bool {
        self.dmabuf_unsupported.load(Ordering::Acquire)
    }
}
