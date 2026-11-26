//! How a finished frame reaches the screen.

/// How the finished frame reaches the screen.
///
/// The variants name the presentation paths a build knows. Their wire
/// strings live in [`crate::protocol::stats_json`], and the `Default` value
/// (`IoSurface`) is only a placeholder for a stats object no presenter has
/// filled in yet — it is not a claim about the running platform.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PresentMode {
    /// Metal renders into an IOSurface that Core Animation composites.
    #[default]
    IoSurface,
    /// A shared texture handed to the compositor (Windows, later).
    SharedTexture,
    /// A DMA-BUF handed to the compositor (Linux, later).
    DmaBuf,
    /// A full-frame copy to the CPU, then a CGImage/bitmap.
    Readback,
}
