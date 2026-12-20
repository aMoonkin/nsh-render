//! The Vulkan demo: a GPU renderer drawing an animated triangle into an NSH
//! viewport.
//!
//! The renderer owns its own loop and its own device: `renderer::VulkanRenderer`
//! brings up an instance and a logical device and draws into a target the
//! host presents without a CPU copy.
//!
//! When the host attaches a stage 2 target pool (`ViewBinding::targets`), the
//! loop acquires a host-owned slot, imports its `IOSurface` (macOS) or shared
//! D3D12 texture (Windows) into Vulkan and submits the lease back. Otherwise
//! it keeps the stage 1 model: the source owns presentation memory — an
//! `IOSurface` imported through `VK_EXT_metal_objects`, handed over as a
//! Metal-backed `Frame::Surface`; an exported D3D12 resource and fences
//! handed over as `Frame::Shared` through its own `TexturePool`; or on Linux
//! a linear Vulkan image exported through `VK_EXT_external_memory_dma_buf`
//! and `VK_KHR_external_memory_fd`, handed over as `Frame::DmaBuf`. Either way
//! the device stays the application's.
//!
//! The crate builds against the facade with no default features, so the
//! graph holds the bridge contract alone; registration is one `components!`
//! body. It is a native example: the web host has no path to a Vulkan
//! device, and the crate compiles empty on targets without one of the three
//! desktop presenters.

#![cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nsh_core::prelude::*;
#[cfg(any(target_vendor = "apple", target_os = "windows"))]
use nsh_render::Frame;
#[cfg(target_vendor = "apple")]
use nsh_render::SharedSurface;
use nsh_render::{
    AttachedView, FrameClock, FrameLease, PhysicalSize, RenderError, RenderEvent, Renderer,
    SourceCapabilities, SourceView, Targets, ViewBinding,
};

pub mod renderer;

use renderer::VulkanRenderer;

/// The source: one Vulkan renderer per attached view.
#[derive(Default)]
pub struct Vulkan {
    /// The display's preferred SDR DMA-BUF format, hinted before attach.
    #[cfg(target_os = "linux")]
    preferred_format: Mutex<Option<nsh_render::FrameFormat>>,
    /// The display's advertised DMA-BUF modifiers and their format.
    #[cfg(target_os = "linux")]
    preferred_modifiers: Mutex<Option<(nsh_render::FrameFormat, Vec<u64>)>>,
}

/// The per-view renderer preferences captured from the host's hints.
#[derive(Default)]
struct Preferences {
    #[cfg(target_os = "linux")]
    format: Option<nsh_render::FrameFormat>,
    #[cfg(target_os = "linux")]
    modifiers: Vec<u64>,
}

impl Renderer for Vulkan {
    /// Apple hands the compositor an IOSurface, Windows a shared D3D12
    /// texture and Linux an exported linear DMA-BUF. No frame touches the
    /// CPU.
    #[cfg(target_vendor = "apple")]
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::iosurface()
    }

    #[cfg(target_os = "windows")]
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::shared_texture()
    }

    #[cfg(target_os = "linux")]
    fn capabilities(&self) -> SourceCapabilities {
        // This source refuses a CPU-readback fallback, so it declares only
        // the DMA-BUF kind it can actually deliver.
        SourceCapabilities::new(
            nsh_render::FrameKinds::DMA_BUF,
            nsh_render::PresentMode::DmaBuf,
            nsh_render::FrameFormat::Rgba8,
            nsh_render::ColorSpace::Srgb,
        )
    }

    fn clock(&self) -> FrameClock {
        // The loop below owns the pacing and presents when it has a frame.
        FrameClock::Pushing
    }

    #[cfg(target_os = "linux")]
    fn prefer_target_format(&self, format: nsh_render::FrameFormat) {
        *self
            .preferred_format
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(format);
    }

    #[cfg(target_os = "linux")]
    fn prefer_dmabuf_modifiers(&self, format: nsh_render::FrameFormat, modifiers: &[u64]) {
        *self
            .preferred_modifiers
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((format, modifiers.to_vec()));
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        let view = Arc::new(VulkanView {
            size: Mutex::new(binding.size),
            visible: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
        });
        let loop_view = view.clone();
        #[allow(unused_mut)]
        let mut preferences = Preferences::default();
        #[cfg(target_os = "linux")]
        {
            preferences.format = *self
                .preferred_format
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let stored = self
                .preferred_modifiers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some((format, modifiers)) = stored {
                if preferences.format.is_none() {
                    preferences.format = Some(format);
                }
                if preferences.format == Some(format) {
                    preferences.modifiers = modifiers;
                }
            }
        }
        thread::spawn(move || run(binding, loop_view, preferences));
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

    #[cfg(target_os = "linux")]
    fn dmabuf_unsupported(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

/// One view's render loop: when the host owns the target pool, draw into its
/// slots (stage 2); otherwise keep the source-owned stage 1 loop.
fn run(binding: ViewBinding, view: Arc<VulkanView>, preferences: Preferences) {
    match binding.targets.clone() {
        Some(targets) => run_targets(&binding, targets, &view),
        None => run_outlet(&binding, &view, &preferences),
    }
}

/// The stage 1 loop: build the device and its own target on the first
/// non-empty size, then render, present and deliver while the view is live.
fn run_outlet(binding: &ViewBinding, view: &Arc<VulkanView>, preferences: &Preferences) {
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
            None => match new_renderer(size, preferences) {
                Ok(created) => {
                    renderer = Some(created);
                    true
                }
                Err(error) => {
                    report(binding, &error);
                    false
                }
            },
            Some(active) if active.size() == size => true,
            Some(active) => match active.resize(size) {
                Ok(()) => true,
                Err(error) => {
                    report(binding, &error);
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
        match deliver(binding, active, lease, size, angle) {
            // A surface the compositor still shows was not rendered into;
            // the credit is already back and the next turn retries.
            Ok(false) => {}
            Ok(true) => {}
            Err(error) => {
                report(binding, &error);
                break;
            }
        }

        thread::sleep(Duration::from_millis(16));
    }
}

/// The stage 2 loop: acquire a slot from the host's pool, draw into it with
/// a device created for the granted format, and submit the lease back.
///
/// The host's [`Targets`] description is the authority for the extent and
/// format. A pool generation bump (a resize or a host device rebuild) is
/// absorbed by the renderer's import cache; a new *format* rebuilds the
/// stage 2 render pass and pipeline. The device itself is reused for the
/// view's lifetime.
fn run_targets(binding: &ViewBinding, targets: Arc<dyn Targets>, view: &Arc<VulkanView>) {
    let start = Instant::now();
    let mut renderer: Option<VulkanRenderer> = None;

    while !view.shutdown.load(Ordering::Relaxed) {
        let description = targets.description();
        if !view.visible.load(Ordering::Relaxed) || description.size.is_empty() {
            thread::sleep(Duration::from_millis(16));
            continue;
        }
        let Some(mut target) = targets.acquire() else {
            // Every slot is still on screen; retry shortly.
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        // The acquired lease is the authority for the granted format: a
        // resize or host rebuild may have changed it between the description
        // above and the acquire.
        let format = targets.description().format;

        if renderer.is_none() {
            match VulkanRenderer::new_for_targets(format, target_adapter_luid(&targets)) {
                Ok(created) => renderer = Some(created),
                Err(error) => {
                    report(binding, &error);
                    break;
                }
            }
        }
        let Some(active) = renderer.as_mut() else {
            break;
        };
        // The granted format is stable per pool in practice; this keeps a
        // host that changes it across generations correct rather than
        // drawing through a stale render pass.
        if let Err(error) = active.ensure_target_format(format) {
            report(binding, &error);
            break;
        }

        let angle = start.elapsed().as_secs_f32();
        let completion = match active.render_host_target(&mut target, angle) {
            Ok(completion) => completion,
            Err(error) => {
                report(binding, &error);
                break;
            }
        };
        // A stale submission (a resize raced the frame) returns the slot to
        // the pool as a success; a closed pool is a normal stop. A real
        // rejection is reported and stops the source.
        if let Err(error) = target.submit(completion) {
            (binding.events)(RenderEvent::Error(error));
            break;
        }

        thread::sleep(Duration::from_millis(16));
    }
}

/// The adapter the source's device must share with the host on Windows,
/// where a shared texture has no meaning across adapters.
#[cfg(target_os = "windows")]
fn target_adapter_luid(targets: &Arc<dyn Targets>) -> Option<nsh_render::AdapterLuid> {
    targets.adapter_luid()
}

/// Every other platform has no cross-adapter shared texture to pin.
#[cfg(not(target_os = "windows"))]
fn target_adapter_luid(_targets: &Arc<dyn Targets>) -> Option<nsh_render::AdapterLuid> {
    None
}

/// Builds the renderer for this platform: Metal-backed IOSurfaces on Apple,
/// shared D3D12 textures on Windows and exported DMA-BUFs on Linux.
#[cfg(target_vendor = "apple")]
fn new_renderer(
    size: PhysicalSize,
    _preferences: &Preferences,
) -> Result<VulkanRenderer, renderer::RendererError> {
    VulkanRenderer::new_surface(size)
}

#[cfg(target_os = "windows")]
fn new_renderer(
    size: PhysicalSize,
    _preferences: &Preferences,
) -> Result<VulkanRenderer, renderer::RendererError> {
    VulkanRenderer::new_shared(size)
}

#[cfg(target_os = "linux")]
fn new_renderer(
    size: PhysicalSize,
    preferences: &Preferences,
) -> Result<VulkanRenderer, renderer::RendererError> {
    VulkanRenderer::new_dmabuf_with_preferences(size, preferences.format, &preferences.modifiers)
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

#[cfg(target_os = "linux")]
fn deliver(
    binding: &ViewBinding,
    renderer: &mut VulkanRenderer,
    lease: FrameLease,
    _size: PhysicalSize,
    angle: f32,
) -> Result<bool, renderer::RendererError> {
    let Some(handoff) = renderer.render_dmabuf(angle)? else {
        return Ok(false);
    };
    let (frame, release, presented) = handoff.into_hooks();
    binding
        .outlet
        .deliver_with_hooks(lease, frame, release, presented);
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

// One registration body for every desktop platform.
nsh_render::components!(
    fn register(components: &nsh_render::Components) {
        nsh_render::register_renderer(components, "vulkan.viewport", Vulkan::default());
    }
);
