//! Host-owned render targets for the web presenter.
//!
//! Stage 1 has a source own its presentation memory and hand the host a
//! finished [`crate::Frame`]; the web presenter then encodes that frame as a
//! PNG and the component shows it through an `<Image>`. Stage 2 inverts the
//! flow for a source attached with
//! [`ViewBinding::targets`](nsh_render_core::ViewBinding::targets): the host
//! owns a browser `<canvas>` and the source draws into it directly.
//!
//! Which canvas a source gets is decided once, from the presentation mode it
//! prefers:
//!
//! - A GPU source ([`PresentMode::WebGpuCanvas`]) receives the canvas
//!   element's opaque surface id. The `nsh-render-web` runtime resolves that
//!   id to the element ([`canvas_for_surface`]) and configures a
//!   `wgpu::Surface` over it, so presentation is a zero-copy swap-chain
//!   hand-off: no `copy_texture_to_buffer`, no PNG, no `Blob` URL, and
//!   `readbackBytes` stays zero.
//! - A CPU source (the portable [`PresentMode::Readback`] declaration)
//!   receives a reusable RGBA8 pixel buffer and the host writes it into a 2D
//!   canvas with one `putImageData`. That is the framework's one copy —
//!   [`PresentMode::Upload`] — not a GPU readback and never a PNG encode.
//!
//! The policy in this file is target-independent so it is unit-tested on the
//! host; the browser half lives in [`wasm`] behind `target_arch = "wasm32"`.

use nsh_render_core::{FrameKinds, PhysicalSize, PresentMode, RenderStats, SourceCapabilities};

/// The storage behind one web pool generation.
///
/// A source's preferred presentation mode picks exactly one backing, so the
/// pool, the lease and the statistics dispatch on a single value rather than
/// a pair of mutually exclusive `Option`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebTargetBacking {
    /// A browser `<canvas>` a WebGPU source configures a surface over.
    WebGpu,
    /// A browser 2D canvas a CPU source fills with `putImageData`.
    Cpu2d,
}

impl WebTargetBacking {
    /// The backing a source's capabilities ask for.
    pub(crate) fn for_source(capabilities: SourceCapabilities) -> Self {
        if capabilities.preferred == PresentMode::WebGpuCanvas
            || capabilities.kinds.contains(FrameKinds::WEBGPU_CANVAS)
        {
            Self::WebGpu
        } else {
            Self::Cpu2d
        }
    }

    /// How a frame on this backing reaches the screen.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn present_mode(self) -> PresentMode {
        match self {
            Self::WebGpu => PresentMode::WebGpuCanvas,
            Self::Cpu2d => PresentMode::Upload,
        }
    }
}

/// One pool's extent and generation.
///
/// The extent is the authority a source renders at: a resize bumps the
/// generation before the source hears about it, so an acquire after the
/// resize reports the new extent and every target acquired before it is
/// recognisably stale. A resize to the same extent is a no-op, so a browser
/// reporting the same size every frame never churns generations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TargetExtent {
    generation: u64,
    size: PhysicalSize,
}

impl TargetExtent {
    /// The first generation at `size`.
    pub(crate) fn new(size: PhysicalSize) -> Self {
        Self {
            generation: 1,
            size,
        }
    }

    /// The current physical extent.
    pub(crate) fn size(self) -> PhysicalSize {
        self.size
    }

    /// The generation acquired targets stamp.
    pub(crate) fn generation(self) -> u64 {
        self.generation
    }

    /// Moves to `size`, bumping the generation. Returns whether it changed.
    pub(crate) fn resize(&mut self, size: PhysicalSize) -> bool {
        if self.size == size {
            return false;
        }
        self.generation = self.generation.saturating_add(1);
        self.size = size;
        true
    }
}

/// The statistics one zero-copy WebGPU canvas frame reports.
pub(crate) fn canvas_target_stats(
    size: PhysicalSize,
    displayed: u64,
    generation: u64,
) -> RenderStats {
    RenderStats {
        displayed,
        generation,
        present_mode: PresentMode::WebGpuCanvas,
        target: size,
        target_bytes: target_bytes(size),
        pool_slots: 1,
        // The canvas swap chain presents the rendered texture in place.
        readback_bytes: 0,
        ..RenderStats::default()
    }
}

/// The statistics one CPU frame written into a 2D canvas reports.
///
/// `readback_bytes` is the granted target's size: the framework copies the
/// source's pixels once, into the canvas, exactly as a native upload does.
pub(crate) fn cpu_target_stats(size: PhysicalSize, displayed: u64, generation: u64) -> RenderStats {
    let target_bytes = target_bytes(size);
    RenderStats {
        displayed,
        generation,
        present_mode: PresentMode::Upload,
        target: size,
        target_bytes,
        pool_slots: 1,
        readback_bytes: target_bytes,
        ..RenderStats::default()
    }
}

/// One target's RGBA8 byte count.
fn target_bytes(size: PhysicalSize) -> u64 {
    u64::from(size.width)
        .saturating_mul(u64::from(size.height))
        .saturating_mul(4)
}

#[cfg(target_arch = "wasm32")]
mod wasm;

#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::{WebTargetPool, queue_capture};
// Every wasm build exposes the surface registry, so a bring-your-own-renderer
// source resolves a `TargetHandle::WebCanvas` without the built-in renderer.
#[cfg(target_arch = "wasm32")]
pub use wasm::canvas_for_surface;
// The runtime (the `renderer` feature) is the only consumer of these.
#[cfg(all(target_arch = "wasm32", feature = "renderer"))]
pub(crate) use wasm::take_captures;

#[cfg(test)]
mod tests;
