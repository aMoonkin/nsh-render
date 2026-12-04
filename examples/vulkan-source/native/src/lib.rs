//! The Vulkan demo: a GPU renderer drawing an animated triangle into an NSH
//! viewport.
//!
//! The renderer owns its own loop and its own device: `renderer::VulkanRenderer`
//! brings up an instance and a logical device and draws into an offscreen
//! image that is presented without a CPU copy. On macOS the image is backed
//! by an `IOSurface` imported through `VK_EXT_metal_objects`, and the source
//! hands the host a Metal-backed `Frame::Surface`. On Windows the image's
//! memory is an exported D3D12 resource (and the fences are exported D3D12
//! fences), and the source hands the host a `Frame::Shared` over its own
//! `TexturePool`. Either way the device stays the application's.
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
#[cfg(target_vendor = "apple")]
use nsh_render::SharedSurface;
use nsh_render::{
    AttachedView, Frame, FrameClock, FrameLease, PhysicalSize, RenderError, RenderEvent, Renderer,
    SourceCapabilities, SourceView, ViewBinding,
};

pub mod renderer;

use renderer::VulkanRenderer;

/// The source: one Vulkan renderer per attached view.
pub struct Vulkan;

impl Renderer for Vulkan {
    /// Apple hands the compositor an IOSurface; Windows hands it a shared
    /// D3D12 texture. Neither frame touches the CPU.
    #[cfg(target_vendor = "apple")]
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::iosurface()
    }

    #[cfg(target_os = "windows")]
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::shared_texture()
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
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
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
        let size = *view.size.lock().unwrap_or_else(|e| e.into_inner());
        if !view.visible.load(Ordering::Relaxed) || size.is_empty() {
            thread::sleep(Duration::from_millis(16));
            continue;
        }

        // A zero-sized attach is legal; the device is built when the view
        // first has pixels to fill.
        let ready = match renderer.as_mut() {
            None => match new_renderer(size) {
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
        match deliver(&binding, active, lease, size, angle) {
            // A surface the compositor still shows was not rendered into;
            // the credit is already back and the next turn retries.
            Ok(false) => {}
            Ok(true) => {}
            Err(error) => {
                report(&binding, &error);
                break;
            }
        }

        thread::sleep(Duration::from_millis(16));
    }
}

/// Builds the renderer for this platform: Metal-backed surfaces on Apple,
/// CPU pixels elsewhere.
#[cfg(target_vendor = "apple")]
fn new_renderer(size: PhysicalSize) -> Result<VulkanRenderer, renderer::RendererError> {
    VulkanRenderer::new_surface(size)
}

#[cfg(target_os = "windows")]
fn new_renderer(size: PhysicalSize) -> Result<VulkanRenderer, renderer::RendererError> {
    VulkanRenderer::new_shared(size)
}

/// Renders one frame and hands it to the host.
///
/// `Ok(false)` means the frame was refused because no slot was free (the
/// credit returns when `lease` drops); `Err` is a real presentation failure
/// the caller reports and stops on.
#[cfg(target_vendor = "apple")]
fn deliver(
    binding: &ViewBinding,
    renderer: &mut VulkanRenderer,
    lease: FrameLease,
    _size: PhysicalSize,
    angle: f32,
) -> Result<bool, renderer::RendererError> {
    let Some(surface) = renderer.render_surface(angle)? else {
        return Ok(false);
    };
    // SAFETY: the renderer owns the IOSurface and keeps it alive; the
    // host's presenter presents synchronously, so the surface outlives the
    // call that reads it.
    let frame = Frame::Surface(unsafe { SharedSurface::from_raw(surface.ptr, surface.size) });
    binding.outlet.deliver(lease, frame);
    Ok(true)
}

#[cfg(target_os = "windows")]
fn deliver(
    binding: &ViewBinding,
    renderer: &mut VulkanRenderer,
    lease: FrameLease,
    _size: PhysicalSize,
    angle: f32,
) -> Result<bool, renderer::RendererError> {
    // The host reports a device that can never open the pool (another
    // adapter) through the pool; that is an explicit failure, not a reason
    // to start reading frames back.
    if renderer.shared_unsupported() {
        return Err(renderer::RendererError(
            "the host cannot open the shared texture pool: the window's D3D11 device is on \
             a different adapter, and this source does not fall back to a CPU readback"
                .to_owned(),
        ));
    }
    let Some(shared) = renderer.render_shared(angle)? else {
        return Ok(false);
    };
    binding.outlet.deliver(lease, Frame::Shared(shared));
    Ok(true)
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
        nsh_render::register_renderer(components, "vulkan.viewport", Vulkan);
    }
);
