//! The frame and tick counters a render worker reports.

use crate::frame::PhysicalSize;
use crate::presentation::PresentMode;

/// Frame and tick counters reported by the default wgpu worker.
///
/// The tick counters describe the worker's frame clock: `ticks` counts the
/// vsync ticks the worker received, `rendered` the frames those ticks
/// produced, and the `skipped_*` counters the ticks that produced none, by
/// reason. `tick_timestamp` and `tick_interval` are the clock time (in the
/// platform clock's seconds) and period of the last tick; `effective_rate`
/// is the measured render rate in frames per second over the trailing
/// second of ticks.
///
/// The presenter fields describe the current target pool: which path a
/// frame takes to the screen (`present_mode` — a CPU readback is never
/// reported as zero-copy), the device generation producing the frames, the
/// pool's target extent and byte size, and its occupancy.
///
/// The `*_ms` timings are in **milliseconds** (unlike `tick_interval`,
/// which is in seconds). They are the average and the worst case over the
/// worker's last completed one-second diagnostic window — the same window
/// `effective_rate` and the pacing log line describe — not per-frame
/// values: a snapshot emitted mid-window carries the previous full window's
/// numbers, and a window without renders reads as zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderStats {
    /// Frames submitted to wgpu. Every frame rendered today is also
    /// submitted, so this advances with `rendered`; a future non-tick
    /// submission would separate them.
    pub submitted: u64,
    /// Frames delivered to the platform presenter — a hand-off count, not
    /// a count of frames the compositor actually put on screen (on Windows
    /// a newer frame may replace an undrawn one before the next paint).
    pub displayed: u64,
    /// Updates folded by the update queue because a newer write to the same
    /// state (a prop, an animated value or a pointer move) superseded them.
    pub coalesced: u64,
    /// Vsync ticks received from the domain's clock.
    pub ticks: u64,
    /// Frames rendered in response to ticks. Today every rendered frame is
    /// submitted in the same turn, so this advances with `submitted`.
    pub rendered: u64,
    /// Ticks skipped because the viewport was invisible or zero-sized.
    pub skipped_invisible: u64,
    /// Ticks skipped because the frame-rate cap held back a render.
    pub skipped_capped: u64,
    /// Ticks that found every target slot busy: the frame is owed and
    /// retried on the completion poll's cadence, so a slow display side
    /// defers frames instead of dropping them.
    pub skipped_busy: u64,
    /// The last tick's platform clock timestamp, in seconds.
    pub tick_timestamp: f64,
    /// The last tick's period, in seconds.
    pub tick_interval: f64,
    /// The measured render rate over the trailing second, in frames per
    /// second.
    pub effective_rate: f32,
    /// How finished frames currently reach the screen.
    pub present_mode: PresentMode,
    /// The device generation producing the frames (0 before the first).
    pub generation: u64,
    /// The target pool's physical extent.
    pub target: PhysicalSize,
    /// The byte count of one pooled target: width × height × the format's
    /// texel size.
    pub target_bytes: u64,
    /// The number of slots in the target pool: the depth the pool was
    /// actually built with (see `WgpuOptions::slots`), so a run can prove
    /// which configuration it measured.
    pub pool_slots: u32,
    /// The slots currently submitted and not yet collected.
    pub pool_in_flight: u32,
    /// Frames the presenter took from the source but did not put on screen,
    /// because showing them would have made the frame path wait: a newer
    /// frame won before the window painted, the shared fence had not been
    /// signalled yet, or the compositor had no room for another frame. A
    /// source therefore never blocks on the presenter; what it loses is
    /// counted here instead.
    pub present_skipped: u64,
    /// Of [`Self::present_skipped`], those dropped because the shared
    /// frame's producer fence value was not complete: the frame was not
    /// safe to copy yet, so it was released unread rather than waited for.
    pub present_skipped_not_ready: u64,
    /// Of [`Self::present_skipped`], those dropped because the composition
    /// swap chain had no frame-latency token: the compositor was still
    /// showing the frames it had, so presenting would have waited.
    pub present_skipped_compositor: u64,
    /// Bytes this frame's presentation copies from the GPU to the CPU, in
    /// bytes. Always 0 on the IOSurface path; the whole padded target on
    /// the readback path. A zero-copy frame may still report scene-side
    /// copies in [`Self::scene_readback_bytes`].
    pub readback_bytes: u64,
    /// Bytes delivered to the scene's readback callback (picks and their
    /// auxiliary channels) since the device generation started. Kept
    /// separate from [`Self::readback_bytes`], which is the presentation
    /// copy: a zero-copy viewport selects without reading its frame back.
    pub scene_readback_bytes: u64,
    /// Bytes the domain's shared resource cache holds across all viewports.
    pub cache_bytes: u64,
    /// Average time to drain the update queue through `scene.update`, in
    /// milliseconds, over the last completed diagnostic second.
    pub update_ms: f64,
    /// The worst `update_ms` sample of that window, in milliseconds.
    pub update_ms_max: f64,
    /// Average CPU time from `scene.render` to `encoder.finish()`, in
    /// milliseconds, over the last completed diagnostic second.
    pub encode_ms: f64,
    /// The worst `encode_ms` sample of that window, in milliseconds.
    pub encode_ms_max: f64,
    /// The 95th percentile `encode_ms` sample of that window, in
    /// milliseconds.
    pub encode_ms_p95: f64,
    /// Average GPU time per frame from the adapter's timestamp queries, in
    /// milliseconds, over the last completed diagnostic second. `0` when the
    /// adapter does not grant GPU timestamps.
    pub gpu_ms: f64,
    /// The worst collected GPU frame time of that window, in milliseconds.
    pub gpu_ms_max: f64,
    /// The 95th percentile GPU frame time of that window, in milliseconds.
    pub gpu_ms_p95: f64,
    /// Average time from submit until the presenter returned, in
    /// milliseconds, over the last completed diagnostic second.
    pub present_ms: f64,
    /// The worst `present_ms` sample of that window, in milliseconds.
    pub present_ms_max: f64,
    /// The 95th percentile `present_ms` sample of that window, in
    /// milliseconds.
    pub present_ms_p95: f64,
    /// Average time from submit until the slot was picked again for a new
    /// frame (the whole slot cycle), in milliseconds, over the last
    /// completed diagnostic second.
    pub slot_cycle_ms: f64,
    /// The worst `slot_cycle_ms` sample of that window, in milliseconds.
    pub slot_cycle_ms_max: f64,
    /// The viewport's render scale: the multiplier the host applies to the
    /// physical target extent beyond the display's own scale (`1.0` is
    /// native resolution). The *effective* scale a scene sees through
    /// `View::scale` is `display_scale × render_scale`.
    pub render_scale: f32,
}

impl Default for RenderStats {
    fn default() -> Self {
        Self {
            submitted: 0,
            displayed: 0,
            coalesced: 0,
            ticks: 0,
            rendered: 0,
            skipped_invisible: 0,
            skipped_capped: 0,
            skipped_busy: 0,
            tick_timestamp: 0.0,
            tick_interval: 0.0,
            effective_rate: 0.0,
            present_mode: PresentMode::default(),
            generation: 0,
            target: PhysicalSize::default(),
            target_bytes: 0,
            pool_slots: 0,
            pool_in_flight: 0,
            present_skipped: 0,
            present_skipped_not_ready: 0,
            present_skipped_compositor: 0,
            readback_bytes: 0,
            scene_readback_bytes: 0,
            cache_bytes: 0,
            update_ms: 0.0,
            update_ms_max: 0.0,
            encode_ms: 0.0,
            encode_ms_max: 0.0,
            encode_ms_p95: 0.0,
            gpu_ms: 0.0,
            gpu_ms_max: 0.0,
            gpu_ms_p95: 0.0,
            present_ms: 0.0,
            present_ms_max: 0.0,
            present_ms_p95: 0.0,
            slot_cycle_ms: 0.0,
            slot_cycle_ms_max: 0.0,
            render_scale: 1.0,
        }
    }
}

#[cfg(test)]
mod tests;
