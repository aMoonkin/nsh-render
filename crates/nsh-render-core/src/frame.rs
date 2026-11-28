//! CPU frames, their physical extent and the presenter-side staleness gate.

/// A physical render-target extent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalSize {
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
}

impl PhysicalSize {
    /// Creates a non-zero target extent.
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Whether rendering is suspended because either axis is empty.
    pub fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// A complete premultiplied-RGBA frame ready for a platform presenter.
///
/// A frame carries no identity of its own: the [`crate::FrameOutlet`]
/// stamps the serial and the generation when the frame is delivered.
#[derive(Debug, Clone, Default)]
pub struct RenderFrame {
    /// Tightly packed RGBA8 pixels.
    pub pixels: Vec<u8>,
    /// The frame's physical extent.
    pub size: PhysicalSize,
}

impl RenderFrame {
    /// A frame of `pixels`, tightly packed, with the physical extent `size`.
    pub fn new(pixels: Vec<u8>, size: PhysicalSize) -> Self {
        Self { pixels, size }
    }
}

/// Presenter-side staleness check for `(serial, generation)` frames.
///
/// Device recovery bumps the generation while the outlet keeps serials
/// increasing, so a frame is current only when it belongs to the newest
/// generation seen and does not go backwards within it. A frame from an
/// older generation must never reach the presenter: `accept` drops it here.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameGate {
    generation: u64,
    serial: u64,
}

impl FrameGate {
    /// Accepts a frame iff it is not stale: a newer generation always wins;
    /// within one generation the serial must not go backwards. The latest
    /// accepted `(generation, serial)` is remembered.
    pub fn accept(&mut self, serial: u64, generation: u64) -> bool {
        let current = generation > self.generation
            || (generation == self.generation && serial >= self.serial);
        if current {
            self.generation = generation;
            self.serial = serial;
        }
        current
    }
}

#[cfg(test)]
mod tests;
