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
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use nsh_render_core::PhysicalSize;

pub(crate) struct ViewportControl {
    visible: AtomicBool,
    continuous: AtomicBool,
    /// The frame-rate cap in frames per second; 0 is `None` (uncapped).
    frame_rate: AtomicU32,
    size: Mutex<PhysicalSize>,
    /// The logical-to-physical scale, as `f32` bits.
    scale_factor: AtomicU32,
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

    pub(crate) fn set_size(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    pub(crate) fn scale_factor(&self) -> f32 {
        f32::from_bits(self.scale_factor.load(Ordering::Relaxed))
    }

    pub(crate) fn set_scale_factor(&self, scale_factor: f32) {
        self.scale_factor
            .store(scale_factor.to_bits(), Ordering::Relaxed);
    }
}
