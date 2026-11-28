//! The minimal frame source: one viewport, a pushing source and CPU
//! gradient frames. The crate builds against the facade with no default
//! features, so the graph holds the bridge contract alone; registration
//! is one `components!` body.
//!
//! Off the native platforms there is nothing to register, so the crate
//! compiles empty, like the platform crates.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use nsh_core::prelude::*;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nsh_render::{
    AttachedView, Frame, FrameClock, FrameSource, PhysicalSize, RenderFrame, SourceCapabilities,
    SourceView, ViewBinding,
};

/// The source: a CPU gradient its loop recomputes per frame.
struct Gradient;

impl FrameSource for Gradient {
    fn capabilities(&self) -> SourceCapabilities {
        // CPU frames everywhere: the default is the whole capability set.
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing // the loop below pushes when a frame is ready.
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        let view = Arc::new(GradientView::default());
        let loop_view = view.clone();
        thread::spawn(move || {
            // The whole loop a pushing source owns: hidden or empty views
            // and a full pool (`acquire` answers no lease) just wait a tick
            // rather than produce frames the presenter cannot take.
            while !loop_view.shutdown.load(Ordering::Relaxed) {
                let size = *loop_view.size.lock().unwrap();
                let visible = loop_view.visible.load(Ordering::Relaxed);
                if visible
                    && !size.is_empty()
                    && let Some(lease) = binding.outlet.acquire()
                {
                    let pixels = gradient(size);
                    binding
                        .outlet
                        .deliver(lease, Frame::Readback(RenderFrame::new(pixels, size)));
                }
                thread::sleep(Duration::from_millis(16));
            }
        });
        AttachedView::new(view)
    }
}

/// The view's half of the loop: what the host may change while frames run.
#[derive(Default)]
struct GradientView {
    visible: AtomicBool,
    size: Mutex<PhysicalSize>,
    shutdown: AtomicBool,
}

impl SourceView for GradientView {
    fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    fn resize(&self, size: PhysicalSize) {
        *self.size.lock().unwrap() = size;
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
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

/// The crate's UI set. This application has no native module of its own:
/// the viewport is the native component registered below, and `App.tsx`
/// imports nothing from here.
#[native_module("minimal-source/native")]
fn native(registry: &mut Registry) {
    let _ = registry;
}

// One registration body for both native platforms.
nsh_render::components!(
    fn register(components: &nsh_render::native::Components) {
        nsh_render::register_source(components, "app.viewport", Gradient);
    }
);
