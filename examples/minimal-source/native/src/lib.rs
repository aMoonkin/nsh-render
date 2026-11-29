//! The minimal renderer: one viewport, a driven source and CPU
//! gradient frames. The crate builds against the facade with no default
//! features, so the graph holds the bridge contract alone; registration
//! is one `components!` body.
//!
//! The same crate compiles for macOS, Windows and the web. On the native
//! platforms the registration body reaches the platform's component
//! registry; on the web it fills `nsh_render::Components`, and the crate's
//! `#[native_module]` exports the host class TSX mounts.
//!
//! Every other target has neither a host nor a registry, so the crate
//! compiles empty there, like the platform crates.

#![cfg(any(target_os = "macos", target_os = "windows", target_arch = "wasm32"))]

use nsh_core::prelude::*;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_arch = "wasm32")]
use nsh_render::RenderFrame;
use nsh_render::{
    AttachedView, EventSink, Frame, FrameClock, FrameOutlet, PhysicalSize, RenderEvent, Renderer,
    SourceCapabilities, SourceView, ViewBinding,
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
            size: Mutex::new(binding.size),
            live: AtomicBool::new(true),
        });
        self.views.lock().unwrap().push(view.clone());
        AttachedView::new(view)
    }

    fn tick(&self, _now: f64, _interval: f64) {
        let mut views = self.views.lock().unwrap();
        views.retain(|view| view.live.load(Ordering::Relaxed));
        for view in views.iter() {
            let size = *view.size.lock().unwrap();
            if !size.is_empty()
                && let Some(frame) = frame(view, size)
            {
                view.outlet.present(frame);
            }
        }
    }
}

/// One frame of the gradient in the platform's presentation form: a
/// framework upload into an IOSurface or shared texture on the native
/// platforms, an explicit readback frame on the web. `None` after a failed
/// upload, which the source reports and skips.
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
    size: Mutex<PhysicalSize>,
    live: AtomicBool,
}

impl SourceView for GradientView {
    fn set_visible(&self, _visible: bool) {} // a driven source is ticked only while visible

    fn resize(&self, size: PhysicalSize) {
        *self.size.lock().unwrap() = size;
    }

    fn shutdown(&self) {
        self.live.store(false, Ordering::Relaxed);
    }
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

// One registration body for macOS, Windows and the web.
nsh_render::components!(
    fn register(components: &nsh_render::Components) {
        nsh_render::register_renderer(components, "app.viewport", Gradient::default());
    }
);
