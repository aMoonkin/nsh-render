//! The presenter state and the drawing primitives.

use nsh_platform_windows::windows::Win32::Graphics::Direct2D::{
    Common::D2D_RECT_F, D2D1_INTERPOLATION_MODE_LINEAR, ID2D1Bitmap1, ID2D1DeviceContext,
};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{FrameFormat, PhysicalSize, RenderError};

pub(crate) use shared::{HostDevices, HostPool, Snapshot};

#[cfg_attr(not(feature = "readback-frames"), allow(dead_code))]
pub(crate) mod readback;
pub(crate) mod shared;
pub(crate) mod stages;

#[derive(Default)]
pub(crate) struct PresenterState {
    /// The physical size and scale (in bits) last sent to the worker.
    pub(crate) resized: Option<(PhysicalSize, u32)>,
    /// The cached frame bitmap of the readback path.
    pub(crate) bitmap: Option<CachedBitmap>,
    /// The capture request, taken by the first frame it matches.
    pub(crate) capture: Option<CaptureRequest>,
    /// The window's D3D11 device set, re-derived from the draw context: a
    /// device NSH replaced is a different one, and the pool opened on the old
    /// one goes with it.
    pub(crate) host: Option<HostDevices>,
    /// The shared pool currently open on the host, if shared frames flow.
    pub(crate) shared: Option<HostPool>,
    /// The window's snapshot of the newest stage 2 host-owned frame, which
    /// later paints redraw and captures read.
    pub(crate) host_target: Option<HostTargetSnapshot>,
    /// A device-loss cause one stage of this turn saw. The composed
    /// presenter takes it after `consume` and rebuilds its device; the drawn
    /// path (NSH owns that device) ignores it.
    pub(crate) device_lost: Option<RenderError>,
    /// Warn-once latches.
    pub(crate) host_warned: bool,
    /// Frames the presenter dropped rather than waited for, cumulative for
    /// the window's lifetime: `present_skipped` counts all of them, the two
    /// reason counters the ones a presenter policy dropped. They survive a
    /// target reset, so a resize does not hide what an earlier layout cost.
    pub(crate) present_skipped: u64,
    pub(crate) present_skipped_not_ready: u64,
    pub(crate) present_skipped_compositor: u64,
    /// What each stage of the composed frame cost this diagnostic second.
    /// They survive a target reset for the same reason the skip counters do:
    /// a new layout is a new set of resources, not a new run.
    pub(crate) stages: stages::Stages,
}

impl PresenterState {
    /// Forgets everything tied to the current target (its device, pool and
    /// bitmaps) and keeps the capture request and the cumulative skip
    /// counters: a resized target is a new set of resources, not a new run.
    pub(crate) fn reset_for_target(&mut self) {
        let capture = self.capture.take();
        let stages = std::mem::take(&mut self.stages);
        *self = PresenterState {
            capture,
            present_skipped: self.present_skipped,
            present_skipped_not_ready: self.present_skipped_not_ready,
            present_skipped_compositor: self.present_skipped_compositor,
            stages,
            ..PresenterState::default()
        };
    }
}

pub(crate) struct CachedBitmap {
    pub(crate) bitmap: ID2D1Bitmap1,
    /// The device generation that produced the frame the bitmap holds.
    #[cfg_attr(not(feature = "readback-frames"), allow(dead_code))]
    pub(crate) generation: u64,
}

/// The window's own copy of one stage 2 host-owned frame and its format.
pub(crate) struct HostTargetSnapshot {
    pub(crate) snapshot: Snapshot,
    /// The texel format the snapshot (and the capture) carries.
    pub(crate) format: FrameFormat,
}

/// Draws `bitmap` across `size` points, stretching it to the viewport.
pub(crate) fn draw_bitmap(dc: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, size: (f32, f32)) {
    let dest = D2D_RECT_F {
        left: 0.0,
        top: 0.0,
        right: size.0,
        bottom: size.1,
    };
    // SAFETY: a COM call on the live context with a live bitmap.
    unsafe {
        dc.DrawBitmap(
            bitmap,
            Some(&dest),
            1.0,
            D2D1_INTERPOLATION_MODE_LINEAR,
            None,
            None,
        );
    }
}
