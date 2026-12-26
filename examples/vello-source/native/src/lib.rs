//! The vello demo: a CPU vector renderer drawing an animated scene into an
//! NSH viewport.
//!
//! The renderer owns its own loop and its own pixels: `vello_cpu` rasterises
//! a `RenderContext` into a `Pixmap`, the source reads those pixels back and
//! hands them to NSH as a CPU frame. Nothing here touches a GPU, which is
//! exactly what the renderer interface promises: a source may produce
//! pixels however it likes.
//!
//! Set `NSH_VELLO_TRACE` to a file path to append a line every thirtieth
//! delivered frame (size and a pixel checksum): the demo's own probe for
//! `nsh run`, where the host's stdout is not the terminal.

#![cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "windows"
))]

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nsh_core::prelude::*;
use nsh_render::{
    AttachedView, EventSink, Frame, FrameClock, FrameFormat, PhysicalSize, RenderEvent, Renderer,
    SourceCapabilities, SourceView, TargetCompletion, TargetHandle, Targets, ViewBinding,
};
use vello_cpu::kurbo::{Circle, Rect, Shape};
use vello_cpu::peniko::color::{AlphaColor, Srgb};
use vello_cpu::{Pixmap, RenderContext, Resources};

/// A straight-alpha sRGB color as the renderer wants it.
fn color(r: f32, g: f32, b: f32, a: f32) -> AlphaColor<Srgb> {
    AlphaColor::new([r, g, b, a])
}

/// The source: one vector scene, recomputed per frame.
pub struct Vello;

impl Renderer for Vello {
    fn capabilities(&self) -> SourceCapabilities {
        // CPU pixels: the portable declaration, and the whole story here.
        SourceCapabilities::readback()
    }

    fn clock(&self) -> FrameClock {
        // The loop below produces frames when it has one, never on a tick.
        FrameClock::Pushing
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        let view = Arc::new(VelloView {
            events: binding.events,
            size: Mutex::new(binding.size),
            scale: Mutex::new(binding.scale),
            visible: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
        });
        let loop_view = view.clone();
        thread::spawn(move || {
            let mut resources = Resources::new();
            let start = Instant::now();
            let mut delivered: u64 = 0;
            while !loop_view.shutdown.load(Ordering::Relaxed) {
                // Stage 2: the host's pool is the authority for the extent.
                // Stage 1 keeps the view's own size.
                let size = match &binding.targets {
                    Some(targets) => targets.description().size,
                    None => *loop_view.size.lock().unwrap_or_else(|e| e.into_inner()),
                };
                let scale = *loop_view.scale.lock().unwrap_or_else(|e| e.into_inner());
                if loop_view.visible.load(Ordering::Relaxed) && !size.is_empty() {
                    let pixels = render(size, scale, start.elapsed().as_secs_f32(), &mut resources);
                    let presented = match &binding.targets {
                        // Write Vello's rows straight into the host's mapped
                        // slot: no upload and no intermediate IOSurface.
                        Some(targets) => present_into_targets(&loop_view, targets, size, &pixels),
                        // Stage 1: the framework's one upload.
                        None => {
                            match present_through_outlet(&binding.outlet, &loop_view, size, &pixels)
                            {
                                Some(presented) => presented,
                                // A failed upload is fatal to the stage 1 loop,
                                // exactly as before stage 2 existed.
                                None => break,
                            }
                        }
                    };
                    if presented {
                        delivered += 1;
                        let checksum: u64 = pixels.iter().step_by(997).map(|b| *b as u64).sum();
                        if delivered % 30 == 1
                            && let Some(path) = std::env::var_os("NSH_VELLO_TRACE")
                        {
                            use std::io::Write;
                            if let Ok(mut file) = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(path)
                            {
                                let _ = writeln!(
                                    file,
                                    "vello: frame {delivered} {}x{} checksum {checksum}",
                                    size.width, size.height
                                );
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(16));
            }
        });
        AttachedView::new(view)
    }
}

/// Writes Vello's tightly packed RGBA8 rows straight into a host-owned CPU
/// slot and submits it.
///
/// The host's description decides the extent and channel order. Returns
/// `false` when the pool is busy, grants no CPU-mapped slot, or hands out a
/// target at an extent other than the one `pixels` was rendered for; the loop
/// then simply tries again on its next pass.
fn present_into_targets(
    view: &VelloView,
    targets: &Arc<dyn Targets>,
    size: PhysicalSize,
    pixels: &[u8],
) -> bool {
    let Some(mut target) = targets.acquire() else {
        return false;
    };
    // A resize between rendering and acquiring leaves the frame at the old
    // extent: return the slot unused instead of shearing rows into the new
    // target.
    if target.size() != size {
        drop(target);
        return false;
    }
    let format = targets.description().format;
    let written = match target.handle() {
        TargetHandle::CpuPixels {
            bytes,
            padded_bytes_per_row,
        } => write_rows(bytes, padded_bytes_per_row, size, pixels, format),
        _ => false,
    };
    if !written {
        // A GPU-backed pool has no mapped pixels; return the slot unused.
        drop(target);
        return false;
    }
    match target.submit(TargetCompletion::ready(1)) {
        Ok(()) => true,
        Err(error) => {
            (view.events)(RenderEvent::Error(error));
            false
        }
    }
}

/// Stage 1: uploads the pixels through the framework's one copy and delivers
/// the frame on the outlet. `None` reports a failed upload, which stops the
/// loop; `Some(false)` means no outlet lease was available this pass.
fn present_through_outlet(
    outlet: &nsh_render::FrameOutlet,
    view: &VelloView,
    size: PhysicalSize,
    pixels: &[u8],
) -> Option<bool> {
    let lease = outlet.acquire()?;
    let Some(frame) = upload(view, size, pixels) else {
        drop(lease);
        return None;
    };
    outlet.deliver(lease, frame);
    Some(true)
}

/// Copies tightly packed RGBA8 rows into a host slot at its stride, swapping
/// red and blue for the `Bgra8` grant. Returns `false` for an HDR grant, a
/// source frame whose length is not exactly this extent (a shrink-resize
/// mismatch would shear the rows), or an under-sized mapping, never
/// panicking.
fn write_rows(
    bytes: &mut [u8],
    padded_bytes_per_row: u32,
    size: PhysicalSize,
    pixels: &[u8],
    format: FrameFormat,
) -> bool {
    if format == FrameFormat::Rgba16Float {
        return false;
    }
    let width = size.width as usize;
    let height = size.height as usize;
    let tight = width * 4;
    let stride = padded_bytes_per_row as usize;
    if stride < tight {
        return false;
    }
    let source_len = tight * height;
    let required = if height == 0 {
        0
    } else {
        stride * (height - 1) + tight
    };
    if pixels.len() != source_len || bytes.len() < required {
        return false;
    }
    for y in 0..height {
        let destination = &mut bytes[y * stride..y * stride + tight];
        destination.copy_from_slice(&pixels[y * tight..y * tight + tight]);
        if format == FrameFormat::Bgra8 {
            for pixel in destination.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
    }
    true
}

/// Writes the rasterised pixels into presentation memory through the
/// framework's upload: an IOSurface on Apple, a shared texture on Windows,
/// a validated readback frame on Linux.
fn upload(view: &VelloView, size: PhysicalSize, pixels: &[u8]) -> Option<Frame> {
    #[cfg(target_vendor = "apple")]
    {
        match nsh_render::cpu::surface(size, pixels) {
            Ok(surface) => Some(Frame::Surface(surface)),
            Err(error) => {
                (view.events)(RenderEvent::Error(error));
                None
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        match nsh_render::cpu::shared(size, pixels) {
            Ok(shared) => Some(Frame::Shared(shared)),
            Err(error) => {
                (view.events)(RenderEvent::Error(error));
                None
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        match nsh_render::cpu::frame(size, pixels) {
            Ok(frame) => Some(frame),
            Err(error) => {
                (view.events)(RenderEvent::Error(error));
                None
            }
        }
    }
}

/// The view's half of the loop: what the host may change while frames run.
struct VelloView {
    events: EventSink,
    size: Mutex<PhysicalSize>,
    scale: Mutex<f32>,
    visible: AtomicBool,
    shutdown: AtomicBool,
}

impl SourceView for VelloView {
    fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    fn resize(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    fn set_scale_factor(&self, scale: f32) {
        *self.scale.lock().unwrap_or_else(|e| e.into_inner()) = scale;
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

/// Rasterises one frame of the scene and returns straight RGBA8.
fn render(size: PhysicalSize, scale: f32, t: f32, resources: &mut Resources) -> Vec<u8> {
    let width = size.width as u16;
    let height = size.height as u16;
    let mut ctx = RenderContext::new(width, height);
    let bar_thickness = (3.0 * scale.max(1.0)) as f64;

    ctx.set_paint(color(0.04, 0.05, 0.08, 1.0));
    ctx.fill_rect(&Rect::new(0.0, 0.0, size.width as f64, size.height as f64));

    // Three orbiting discs, each on its own phase.
    let cx = size.width as f64 / 2.0;
    let cy = size.height as f64 / 2.0;
    let orbit = (size.width.min(size.height) as f64) * 0.22;
    let radius = (size.width.min(size.height) as f64) * 0.16;
    let colors = [
        color(0.95, 0.35, 0.30, 0.85),
        color(0.30, 0.75, 0.95, 0.85),
        color(0.98, 0.78, 0.25, 0.85),
    ];
    for (i, shade) in colors.iter().enumerate() {
        let phase = t * 0.9 + i as f32 * std::f32::consts::TAU / 3.0;
        let x = cx + (phase.cos() as f64) * orbit;
        let y = cy + (phase.sin() as f64) * orbit;
        ctx.set_paint(*shade);
        ctx.fill_path(&Circle::new((x, y), radius).into_path(0.01));
    }

    // A sweeping bar across the lower third.
    let bar_top = size.height as f64 * 0.78;
    let bar = Rect::new(
        0.0,
        bar_top,
        (size.width as f64) * (((t * 0.35).sin() as f64 * 0.5) + 0.5),
        bar_top + bar_thickness,
    );
    ctx.set_paint(color(0.35, 0.85, 0.65, 0.9));
    ctx.fill_rect(&bar);

    ctx.flush();
    let mut pixmap = Pixmap::new(width, height);
    ctx.render(&mut pixmap, resources);

    // `Pixmap` stores premultiplied RGBA8; NSH frames are straight RGBA8.
    let mut out = Vec::with_capacity(pixmap.data().len() * 4);
    for pixel in pixmap.data() {
        let (r, g, b, a) = (pixel.r, pixel.g, pixel.b, pixel.a);
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            out.extend_from_slice(&[r, g, b, a]);
        } else {
            let un = |c: u8| ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8;
            out.extend_from_slice(&[un(r), un(g), un(b), a]);
        }
    }
    out
}

/// The crate's UI set: no native module of its own, only the viewport.
#[native_module("vello-source/native")]
fn native(registry: &mut Registry) {
    // An empty set on the native platforms: the viewport is the native
    // component registered below. The example is native-only, so the
    // macro's web entry is never called.
    let _ = registry;
}

// One registration body for the native platforms.
nsh_render::components!(
    fn register(components: &nsh_render::Components) {
        nsh_render::register_renderer(components, "vello.viewport", Vello);
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    /// The spike: one frame of the scene rasterises to opaque RGBA8 of the
    /// requested extent, with the animation's shapes actually drawn.
    #[test]
    fn one_frame_rasterises_to_opaque_pixels() {
        let mut resources = Resources::new();
        let size = PhysicalSize::new(96, 64);
        let pixels = render(size, 1.0, 0.0, &mut resources);

        assert_eq!(pixels.len(), 96 * 64 * 4, "RGBA8 of the requested extent");
        assert!(
            pixels.chunks(4).all(|p| p[3] == 255),
            "the scene paints an opaque background"
        );
        assert!(
            pixels
                .chunks(4)
                .any(|p| p[0] > 120 || p[1] > 120 || p[2] > 120),
            "the shapes are visible over the background"
        );
    }

    /// Time advances the scene: two frames a quarter second apart differ.
    #[test]
    fn time_changes_the_frame() {
        let mut resources = Resources::new();
        let size = PhysicalSize::new(96, 64);
        let first = render(size, 1.0, 0.0, &mut resources);
        let later = render(size, 1.0, 0.5, &mut resources);
        assert_ne!(first, later, "the animation advances with time");
    }
}
