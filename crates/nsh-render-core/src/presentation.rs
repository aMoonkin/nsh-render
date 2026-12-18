//! How a finished frame reaches the screen, and what its texels mean.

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
    /// A DMA-BUF handed to the compositor (Linux zero-copy path, planned).
    DmaBuf,
    /// A full-frame copy to the CPU, then a CGImage/bitmap.
    Readback,
    /// CPU pixels written into presentation memory by the framework — the
    /// one copy a CPU source pays, not a GPU readback. The framework owns
    /// the upload; the source only produced pixels.
    Upload,
    /// A browser `<canvas>` the source draws into directly: a WebGPU
    /// surface for a GPU source, or `putImageData` for a CPU source. The
    /// host owns the canvas, so no frame crosses the WebAssembly boundary.
    WebGpuCanvas,
}

/// The texel layout of a frame's presentation representation.
///
/// A CPU readback frame ([`crate::RenderFrame`]) is always
/// [`FrameFormat::Rgba8`]; the variants exist so a source can declare the
/// layout of a zero-copy representation a host has to open.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameFormat {
    /// One byte per channel, red first: the portable readback layout.
    #[default]
    Rgba8,
    /// One byte per channel, blue first: the Apple presentation layout.
    Bgra8,
    /// Half-float per channel, red first: the HDR presentation layout.
    Rgba16Float,
}

impl FrameFormat {
    /// The label the wire protocol carries.
    pub fn label(self) -> &'static str {
        match self {
            Self::Rgba8 => "rgba8",
            Self::Bgra8 => "bgra8",
            Self::Rgba16Float => "rgba16f",
        }
    }

    /// The bytes one texel of this format occupies.
    pub fn bytes_per_texel(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Bgra8 => 4,
            Self::Rgba16Float => 8,
        }
    }
}

/// The color space of the final target's texels.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColorSpace {
    /// Standard sRGB, what every current presenter shows.
    #[default]
    Srgb,
    /// Linear values shown without conversion.
    Linear,
    /// Extended linear sRGB: HDR values reach the display unchanged.
    Hdr,
}

impl ColorSpace {
    /// The label capability reports and the `targetChanged` event carry.
    pub fn label(self) -> &'static str {
        match self {
            Self::Srgb => "srgb",
            Self::Linear => "linear",
            Self::Hdr => "hdr",
        }
    }
}

/// How the final target's alpha composes with what is behind the viewport.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AlphaMode {
    /// The target covers the viewport; alpha is ignored.
    #[default]
    Opaque,
    /// The target composites over the window with premultiplied alpha.
    Premultiplied,
}

impl AlphaMode {
    /// The label capability reports and the `targetChanged` event carry.
    pub fn label(self) -> &'static str {
        match self {
            Self::Opaque => "opaque",
            Self::Premultiplied => "premultiplied",
        }
    }
}
