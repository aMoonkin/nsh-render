//! The Vulkan demo: a GPU renderer drawing an animated triangle into an NSH
//! viewport.
//!
//! The renderer owns its own loop and its own device: [`renderer::VulkanRenderer`]
//! brings up an instance and a logical device, draws into an offscreen
//! `VK_FORMAT_R8G8B8A8_UNORM` image and copies it back to CPU memory. The
//! source hands those pixels to NSH as `Frame::Readback`, which is the whole
//! of this stage: the frames cross the bridge, the device stays the
//! application's.
//!
//! The crate builds against the facade with no default features, so the
//! graph holds the bridge contract alone; registration is one `components!`
//! body. It is a native example: the web host has no path to a Vulkan
//! device, and the crate compiles empty on targets without one of the two
//! native presenters.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nsh_core::prelude::*;
use nsh_render::{
    AttachedView, Frame, FrameClock, FrameSource, PhysicalSize, RenderError, RenderEvent,
    RenderFrame, SourceCapabilities, SourceView, ViewBinding,
};

pub mod renderer;

use renderer::VulkanRenderer;

/// The source: one Vulkan renderer per attached view.
pub struct Vulkan;

impl FrameSource for Vulkan {
    fn capabilities(&self) -> SourceCapabilities {
        // The frames are copied out of the device: CPU readback, RGBA8, sRGB.
        SourceCapabilities::readback()
    }

    fn clock(&self) -> FrameClock {
        // The loop below owns the pacing and presents when it has a frame.
        FrameClock::Pushing
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        let view = Arc::new(VulkanView {
            size: Mutex::new(binding.size),
            visible: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
        });
        let loop_view = view.clone();
        thread::spawn(move || run(binding, loop_view));
        AttachedView::new(view)
    }
}

/// The view's half of the loop: what the host may change while frames run.
struct VulkanView {
    size: Mutex<PhysicalSize>,
    visible: AtomicBool,
    shutdown: AtomicBool,
}

impl SourceView for VulkanView {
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

/// One view's render loop: build the device on the first non-empty size,
/// then render, read back and deliver while the view is live.
fn run(binding: ViewBinding, view: Arc<VulkanView>) {
    let start = Instant::now();
    let mut renderer: Option<VulkanRenderer> = None;

    while !view.shutdown.load(Ordering::Relaxed) {
        let size = *view.size.lock().unwrap();
        if !view.visible.load(Ordering::Relaxed) || size.is_empty() {
            thread::sleep(Duration::from_millis(16));
            continue;
        }

        // A zero-sized attach is legal; the device is built when the view
        // first has pixels to fill.
        let ready = match renderer.as_mut() {
            None => match VulkanRenderer::new(size) {
                Ok(created) => {
                    renderer = Some(created);
                    true
                }
                Err(error) => {
                    report(&binding, &error);
                    false
                }
            },
            Some(active) if active.size() == size => true,
            Some(active) => match active.resize(size) {
                Ok(()) => true,
                Err(error) => {
                    report(&binding, &error);
                    false
                }
            },
        };
        if !ready {
            break;
        }

        // A pushing source takes a credit before producing, so it never
        // runs ahead of what the presenter released.
        let Some(lease) = binding.outlet.acquire() else {
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        let Some(active) = renderer.as_mut() else {
            break;
        };
        let angle = start.elapsed().as_secs_f32();
        match active.render(angle) {
            Ok(pixels) => binding
                .outlet
                .deliver(lease, Frame::Readback(RenderFrame::new(pixels, size))),
            Err(error) => {
                drop(lease);
                report(&binding, &error);
                break;
            }
        }

        thread::sleep(Duration::from_millis(16));
    }
}

/// Reports a renderer failure to the host and stops producing: the demo has
/// no device-loss recovery.
fn report(binding: &ViewBinding, error: &renderer::RendererError) {
    (binding.events)(RenderEvent::Error(RenderError::unavailable(format!(
        "vulkan: {error}"
    ))));
}

/// The crate's UI set: no native module of its own, only the viewport.
#[native_module("vulkan-source/native")]
fn native(registry: &mut Registry) {
    // The macro's web entry does nothing off WebAssembly; this crate does
    // not build for the web, so the registry is unused here.
    __nsh_render_components_web(registry);
}

// One registration body for both native platforms.
nsh_render::components!(
    fn register(components: &nsh_render::Components) {
        nsh_render::register_source(components, "vulkan.viewport", Vulkan);
    }
);
