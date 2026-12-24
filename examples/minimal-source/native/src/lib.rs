//! The minimal renderer: one viewport, a driven source and CPU
//! gradient frames. The crate builds against the facade with no default
//! features, so the graph holds the bridge contract alone; registration
//! is one `components!` body.
//!
//! The same crate compiles for macOS, Windows, Linux, iOS and the web. On the
//! native platforms the registration body reaches the platform's component
//! registry; on the web it fills `nsh_render::Components`, and the crate's
//! `#[native_module]` exports the host class TSX mounts.
//!
//! Every other target has neither a host nor a registry, so the crate
//! compiles empty there, like the platform crates.

#![cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_arch = "wasm32"
))]

use nsh_core::prelude::*;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_arch = "wasm32")]
use nsh_render::RenderFrame;
use nsh_render::{
    AttachedView, EventSink, Frame, FrameClock, FrameFormat, FrameOutlet, PhysicalSize,
    RenderEvent, Renderer, SourceCapabilities, SourceView, TargetCompletion, TargetHandle, Targets,
    ViewBinding,
};

/// The source: a CPU gradient its views recompute on every tick.
///
/// Driven, not pushing: the platform's clock ticks the source, so the
/// browser never needs a thread (which WebAssembly cannot start) and the
/// host keeps the pacing on every platform.
#[derive(Default)]
struct Gradient {
    views: Mutex<Vec<Arc<GradientView>>>,
}

impl Renderer for Gradient {
    fn capabilities(&self) -> SourceCapabilities {
        // CPU frames everywhere: the default is the whole capability set.
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Driven // the platform ticks; the source renders then.
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        let view = Arc::new(GradientView {
            outlet: binding.outlet,
            events: binding.events,
            // Stage 2: the host's pool, when the binding carries one.
            targets: binding.targets,
            size: Mutex::new(binding.size),
            live: AtomicBool::new(true),
        });
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(view.clone());
        AttachedView::new(view)
    }

    fn tick(&self, _now: f64, _interval: f64) {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.retain(|view| view.live.load(Ordering::Relaxed));
        for view in views.iter() {
            let size = *view.size.lock().unwrap_or_else(|e| e.into_inner());
            if size.is_empty() {
                continue;
            }
            if let Some(targets) = view.targets.clone() {
                view.render_into_targets(&targets);
            } else if let Some(frame) = frame(view, size) {
                view.outlet.present(frame);
            }
        }
    }
}

/// One frame of the gradient in the platform's presentation form: a
/// framework upload into an IOSurface or shared texture on macOS, iOS and
/// Windows, a validated readback frame on Linux and the web. `None` after a
/// failed upload, which the source reports and skips.
fn frame(view: &GradientView, size: PhysicalSize) -> Option<Frame> {
    let pixels = gradient(size);
    #[cfg(target_vendor = "apple")]
    {
        match nsh_render::cpu::surface(size, &pixels) {
            Ok(surface) => Some(Frame::Surface(surface)),
            Err(error) => {
                (view.events)(RenderEvent::Error(error));
                None
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        match nsh_render::cpu::shared(size, &pixels) {
            Ok(shared) => Some(Frame::Shared(shared)),
            Err(error) => {
                (view.events)(RenderEvent::Error(error));
                None
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        match nsh_render::cpu::frame(size, &pixels) {
            Ok(frame) => Some(frame),
            Err(error) => {
                (view.events)(RenderEvent::Error(error));
                None
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = view;
        Some(Frame::Readback(RenderFrame::new(pixels, size)))
    }
}

/// The view's half of the source: the size the host reported and whether
/// it is still alive.
struct GradientView {
    outlet: FrameOutlet,
    events: EventSink,
    /// The host's stage 2 pool, when the host attached one. Present, the
    /// gradient is written straight into the acquired slot; absent, the
    /// source keeps the stage 1 `frame` path.
    targets: Option<Arc<dyn Targets>>,
    size: Mutex<PhysicalSize>,
    live: AtomicBool,
}

impl GradientView {
    /// Writes one gradient frame directly into a host-owned CPU slot.
    ///
    /// The host's description is the authority for the extent and channel
    /// order, and the write touches only the mapping the lease exposes: no
    /// intermediate pixel buffer and no framework upload. A pool with no CPU
    /// mapping falls back to the stage 1 `frame` path so a non-CPU host never
    /// drops a frame.
    fn render_into_targets(&self, targets: &Arc<dyn Targets>) {
        let Some(mut target) = targets.acquire() else {
            // Every slot is still on screen; skip this tick.
            return;
        };
        let size = target.size();
        let format = targets.description().format;
        let written = match target.handle() {
            TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row,
            } => write_gradient(bytes, padded_bytes_per_row, size, format),
            _ => false,
        };
        if written {
            // A CPU frame is ready the moment the write returns.
            if let Err(error) = target.submit(TargetCompletion::ready(1)) {
                (self.events)(RenderEvent::Error(error));
            }
        } else {
            drop(target);
            if let Some(frame) = frame(self, size) {
                self.outlet.present(frame);
            }
        }
    }
}

impl SourceView for GradientView {
    fn set_visible(&self, _visible: bool) {} // a driven source is ticked only while visible

    fn resize(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    fn shutdown(&self) {
        self.live.store(false, Ordering::Relaxed);
    }
}

/// Writes the gradient directly into a host slot's mapped rows.
///
/// The rows start at `padded_bytes_per_row`; the host's granted `format`
/// decides the channel order (`Bgra8` on macOS and iOS Core Animation). Returns
/// `false` for an HDR grant or a mapping too small for the extent, so the
/// caller can fall back without panicking.
fn write_gradient(
    bytes: &mut [u8],
    padded_bytes_per_row: u32,
    size: PhysicalSize,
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
    let required = if height == 0 {
        0
    } else {
        stride * (height - 1) + tight
    };
    if bytes.len() < required {
        return false;
    }
    for y in 0..height {
        let row = &mut bytes[y * stride..y * stride + tight];
        for x in 0..width {
            let i = x * 4;
            let red = 32;
            let green = (y as u32 * 255 / size.height.max(1)) as u8;
            let blue = (x as u32 * 255 / size.width.max(1)) as u8;
            if format == FrameFormat::Bgra8 {
                row[i] = blue;
                row[i + 1] = green;
                row[i + 2] = red;
            } else {
                row[i] = red;
                row[i + 1] = green;
                row[i + 2] = blue;
            }
            row[i + 3] = 255;
        }
    }
    true
}

/// A CPU gradient: the blue channel along x, the green along y.
fn gradient(size: PhysicalSize) -> Vec<u8> {
    let mut pixels = vec![0; size.width as usize * size.height as usize * 4];
    for y in 0..size.height {
        for x in 0..size.width {
            let i = ((y * size.width + x) * 4) as usize;
            pixels[i] = 32;
            pixels[i + 1] = (y * 255 / size.height.max(1)) as u8;
            pixels[i + 2] = (x * 255 / size.width.max(1)) as u8;
            pixels[i + 3] = 255;
        }
    }
    pixels
}

/// The crate's UI set. On the native platforms it registers nothing of its
/// own; on the web the entry installs the host class and publishes the
/// viewport's source, which `App.tsx` mounts with `renderComponent`.
#[native_module("minimal-source/native")]
fn native(registry: &mut Registry) {
    __nsh_render_components_web(registry);
}

// One registration body for macOS, iOS, Windows, Linux and the web.
nsh_render::components!(
    fn register(components: &nsh_render::Components) {
        nsh_render::register_renderer(components, "app.viewport", Gradient::default());
    }
);
