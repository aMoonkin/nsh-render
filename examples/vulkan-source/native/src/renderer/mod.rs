//! The Vulkan renderer the demo brings: one rotating triangle drawn into a
//! target the host presents.
//!
//! This is the renderer an application already owns, reduced to the smallest
//! thing that still exercises a real device: its own instance and logical
//! device, its own command buffer and fence. Two target models are
//! supported:
//!
//! - **Stage 1** — the source owns its presentation memory. A target is
//!   either CPU pixels copied out of an offscreen image (the headless path),
//!   a Metal-backed IOSurface the platform composites directly on Apple
//!   (imported with `VK_EXT_metal_objects`), or — on Windows — a shared D3D12
//!   resource the host opens through its NT handle
//!   (`VK_KHR_external_memory_win32`), ordered by exported D3D12 fences
//!   (`VK_KHR_external_semaphore_win32`); on Linux a linear image exported
//!   through `VK_EXT_external_memory_dma_buf` / `VK_KHR_external_memory_fd`
//!   and handed over as `Frame::DmaBuf`.
//! - **Stage 2** — the host owns the target pool. [`VulkanRenderer::new_for_targets`]
//!   imports the platform object behind each acquired [`nsh_render::TargetHandle`] and
//!   [`VulkanRenderer::render_host_target`] draws into it; the cache that
//!   makes those imports cheap lives in the private `host_targets` module.
//!
//! `ash` loads the Vulkan loader at run time, so the crate links no Vulkan
//! and builds where none is installed.
//!
//! `VK_KHR_portability_enumeration` and the enumeration flag are both
//! required on macOS: MoltenVK is a portability implementation, and without
//! them `vkCreateInstance` answers `ERROR_INCOMPATIBLE_DRIVER`.

use std::fmt;

use ash::vk;
use nsh_render::{
    AcquiredTarget, AdapterLuid, FrameFormat, PhysicalSize, TargetCompletion, TargetHandle,
};

mod host_targets;

use host_targets::HostTargetsCache;

#[cfg(target_vendor = "apple")]
use std::ffi::c_void;
#[cfg(target_vendor = "apple")]
use std::ptr::NonNull;

#[cfg(target_vendor = "apple")]
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
#[cfg(target_vendor = "apple")]
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceColorSpace, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};

#[cfg(target_os = "windows")]
use nsh_render::{SharedFrame, SharedHandles, TARGET_SLOTS, TexturePool};
#[cfg(target_os = "windows")]
use std::ffi::c_void;
#[cfg(target_os = "windows")]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[cfg(target_os = "linux")]
use nsh_render::{AlphaMode, ColorSpace, DmaBufFrame, DmaBufPlane, Frame, TARGET_SLOTS};
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// The DRM format modifier for row-major (linear) memory.
#[cfg(target_os = "linux")]
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// SPIR-V for the two stages, compiled from the GLSL beside them
/// (`--target-env vulkan1.2`). Committed so the crate needs no shader
/// compiler to build.
const VERTEX_SPIRV: &[u8] = include_bytes!("../../shaders/triangle.vert.spv");
const FRAGMENT_SPIRV: &[u8] = include_bytes!("../../shaders/triangle.frag.spv");

/// The clear colour the test uses to tell the triangle from the background.
pub(crate) const CLEAR_COLOR: [f32; 4] = [0.04, 0.05, 0.09, 1.0];

/// The `BGRA` IOSurface pixel format, memory order B, G, R, A.
#[cfg(target_vendor = "apple")]
const IOSURFACE_BGRA: i32 = 0x4247_5241;

/// `VK_EXTERNAL_MEMORY_HANDLE_TYPE_MTLHEAP_BIT_EXT`: the handle type that
/// tells MoltenVK an image is backed by Metal memory rather than a heap it
/// allocates. ash 0.38 does not generate the Metal members of the flag set,
/// so the bit is spelled out.
#[cfg(target_vendor = "apple")]
const MTLHEAP_HANDLE_TYPE: u32 = 0x0004_0000;

/// How a renderer hands its frames to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// CPU pixels copied out of the offscreen image.
    Readback,
    /// A Metal-backed IOSurface the platform composites directly.
    #[cfg(target_vendor = "apple")]
    Surface,
    /// A shared D3D12 texture the presenter opens through NT handles.
    #[cfg(target_os = "windows")]
    Shared,
    /// A linear Vulkan image exported as a DMA-BUF the GTK presenter imports.
    #[cfg(target_os = "linux")]
    DmaBuf,
}

/// Selects a free DMA-BUF slot round-robin from `cursor`: not held by a
/// delivery and not the slot the presenter confirmed on screen (stored as
/// `index + 1`, 0 = none).
#[cfg(target_os = "linux")]
fn select_dmabuf_slot(
    slot_count: usize,
    cursor: usize,
    shown: usize,
    held: impl Fn(usize) -> bool,
) -> Option<usize> {
    if slot_count == 0 {
        return None;
    }
    let start = cursor % slot_count;
    (0..slot_count)
        .map(|offset| (start + offset) % slot_count)
        .find(|&index| !held(index) && shown != index + 1)
}

/// One exported plane of a stage 1 DMA-BUF slot.
#[cfg(target_os = "linux")]
struct DmaBufPlaneData {
    fd: OwnedFd,
    offset: u32,
    stride: u32,
}

/// One DMA-BUF target slot: the exported image, its attachments and the
/// slot state shared with the presentation hooks.
#[cfg(target_os = "linux")]
struct DmaBufSlot {
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    image_view: vk::ImageView,
    framebuffer: vk::Framebuffer,
    /// The exported planes, kept open while the slot exists.
    planes: Vec<DmaBufPlaneData>,
    /// The DRM format modifier of the exported memory.
    modifier: u64,
    /// Whether a delivered frame still holds this slot.
    held: Arc<AtomicBool>,
    /// Whether a frame has been submitted from this slot (its image is in
    /// the external `GENERAL` layout and needs an acquire barrier to reuse).
    exported: bool,
}

/// Releases a DMA-BUF slot when a handoff is dropped without its hooks being
/// taken.
#[cfg(target_os = "linux")]
struct DmaBufHold(Option<Arc<AtomicBool>>);

#[cfg(target_os = "linux")]
impl DmaBufHold {
    fn disarm(mut self) -> Option<Arc<AtomicBool>> {
        self.0.take()
    }
}

#[cfg(target_os = "linux")]
impl Drop for DmaBufHold {
    fn drop(&mut self) {
        if let Some(held) = self.0.take() {
            held.store(false, Ordering::Release);
        }
    }
}

/// One DMA-BUF frame plus the source-side slot state its delivery hooks
/// update. The hooks let the renderer reclaim a slot exactly when the host
/// drops the delivery and keep the confirmed on-screen slot out of reuse.
#[cfg(target_os = "linux")]
pub struct DmaBufHandoff {
    frame: Frame,
    slot: usize,
    held: DmaBufHold,
    shown: Arc<AtomicUsize>,
}

#[cfg(target_os = "linux")]
impl DmaBufHandoff {
    /// Splits the handoff into the frame and the `(release, presented)`
    /// hooks for [`nsh_render::FrameOutlet::deliver_with_hooks`].
    pub fn into_hooks(
        self,
    ) -> (
        Frame,
        impl FnOnce() + Send + 'static,
        impl FnOnce() + Send + 'static,
    ) {
        let Self {
            frame,
            slot,
            held,
            shown,
        } = self;
        let held = held.disarm();
        let release = move || {
            if let Some(held) = held {
                held.store(false, Ordering::Release);
            }
        };
        let presented = move || {
            shown.store(slot + 1, Ordering::Release);
        };
        (frame, release, presented)
    }
}

/// One surface-backed frame ready for the host: the live `IOSurfaceRef` and
/// its extent. The renderer keeps the surface alive until the presenter's
/// synchronous present call returns.
#[cfg(target_vendor = "apple")]
#[derive(Debug, Clone, Copy)]
pub struct SurfaceFrame {
    /// The live `IOSurfaceRef`, valid until the presenter returns.
    pub ptr: NonNull<c_void>,
    /// The frame's physical extent.
    pub size: PhysicalSize,
}

/// One vertex: the pipeline reads a position and a colour.
#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    position: [f32; 2],
    color: [f32; 3],
}

/// A triangle around the origin; the vertex shader rotates it by the push
/// constant.
const TRIANGLE: [Vertex; 3] = [
    Vertex {
        position: [0.0, 0.6],
        color: [0.95, 0.35, 0.30],
    },
    Vertex {
        position: [-0.55, -0.35],
        color: [0.30, 0.85, 0.55],
    },
    Vertex {
        position: [0.55, -0.35],
        color: [0.30, 0.60, 0.95],
    },
];

/// A renderer failure with a diagnostic.
#[derive(Debug)]
pub struct RendererError(pub String);

impl fmt::Display for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RendererError {}

impl From<vk::Result> for RendererError {
    fn from(result: vk::Result) -> Self {
        Self(format!("Vulkan call failed: {result:?}"))
    }
}

/// Destroys the Vulkan handles created so far when a renderer constructor
/// returns early with an error. On success the constructor sets `armed` to
/// `false` before moving the handles into the renderer.
struct DeviceCleanup {
    armed: bool,
    instance: Option<ash::Instance>,
    device: Option<ash::Device>,
    command_pool: Option<vk::CommandPool>,
    render_pass: Option<vk::RenderPass>,
    pipeline_layout: Option<vk::PipelineLayout>,
    pipeline: Option<vk::Pipeline>,
    vertex_buffer: Option<vk::Buffer>,
    vertex_memory: Option<vk::DeviceMemory>,
}

impl DeviceCleanup {
    fn new(instance: ash::Instance) -> Self {
        Self {
            armed: true,
            instance: Some(instance),
            device: None,
            command_pool: None,
            render_pass: None,
            pipeline_layout: None,
            pipeline: None,
            vertex_buffer: None,
            vertex_memory: None,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DeviceCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // SAFETY: every handle below was created by these devices and is
        // not referenced by any submission; children are destroyed before
        // the device and instance they belong to.
        unsafe {
            if let Some(device) = self.device.take() {
                if let Some(pool) = self.command_pool.take() {
                    device.destroy_command_pool(pool, None);
                }
                if let Some(pipeline) = self.pipeline.take() {
                    device.destroy_pipeline(pipeline, None);
                }
                if let Some(layout) = self.pipeline_layout.take() {
                    device.destroy_pipeline_layout(layout, None);
                }
                if let Some(render_pass) = self.render_pass.take() {
                    device.destroy_render_pass(render_pass, None);
                }
                if let Some(buffer) = self.vertex_buffer.take() {
                    device.destroy_buffer(buffer, None);
                }
                if let Some(memory) = self.vertex_memory.take() {
                    device.free_memory(memory, None);
                }
                device.destroy_device(None);
            }
            if let Some(instance) = self.instance.take() {
                instance.destroy_instance(None);
            }
        }
    }
}

/// Whether a Vulkan loader and at least one physical device are present.
///
/// The headless test skips when this is false: the macOS CI runner has no
/// MoltenVK, and a missing loader is a reason to skip, not to fail.
pub fn vulkan_available() -> bool {
    // SAFETY: loading the system Vulkan loader only resolves its entry
    // points; `Entry::load` documents this as the intended use. Nothing
    // loaded from the entry outlives the entry and instance created here.
    let entry = match unsafe { ash::Entry::load() } {
        Ok(entry) => entry,
        Err(_) => return false,
    };
    let instance = match create_instance(&entry) {
        Ok(instance) => instance,
        Err(_) => return false,
    };
    // SAFETY: `instance` is live and was created by this entry; the
    // returned devices belong to it.
    let available =
        unsafe { instance.enumerate_physical_devices() }.is_ok_and(|devices| !devices.is_empty());
    // SAFETY: nothing created from this instance is alive any more, and the
    // entry outlives the instance it created.
    unsafe { instance.destroy_instance(None) };
    available
}

/// One IOSurface-backed target slot: the surface, the MoltenVK image that
/// aliases it, and the attachments the render pass needs.
#[cfg(target_vendor = "apple")]
struct SurfaceSlot {
    surface: CFRetained<IOSurfaceRef>,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    image_view: vk::ImageView,
    framebuffer: vk::Framebuffer,
}

/// One shared D3D12-texture target slot: the MoltenVK-free Vulkan image the
/// driver exports as a shared D3D12 resource, its attachments, and the
/// `produced` fence value its last frame carried.
#[cfg(target_os = "windows")]
struct SharedSlot {
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    image_view: vk::ImageView,
    framebuffer: vk::Framebuffer,
    /// The frame value the slot's last presentation signalled; 0 before the
    /// first frame, so the first reuse waits for nothing.
    last_value: u64,
}

/// The renderer's side of the shared-texture handshake: the adapter, the
/// extent and the one-time NT-handle record the host opens.
///
/// It is the [`TexturePool`] the contract hands to the presenter, so the
/// host can open the textures on its own device and report back.
#[cfg(target_os = "windows")]
struct SharedPool {
    adapter_luid: AdapterLuid,
    size: PhysicalSize,
    handles: Mutex<Option<SharedHandles>>,
    /// The host said it can never open this pool (another adapter).
    rejected: AtomicBool,
    /// The host opened the pool.
    accepted: AtomicBool,
}

#[cfg(target_os = "windows")]
impl SharedPool {
    fn new(adapter_luid: AdapterLuid, size: PhysicalSize) -> Self {
        Self {
            adapter_luid,
            size,
            handles: Mutex::new(None),
            rejected: AtomicBool::new(false),
            accepted: AtomicBool::new(false),
        }
    }

    /// Whether the host refused the pool for good: the devices cannot meet,
    /// so the source reports the failure instead of presenting.
    fn unsupported(&self) -> bool {
        self.rejected.load(Ordering::Acquire)
    }

    /// Whether the host opened the pool: frames reach the screen with no CPU
    /// copy.
    fn is_accepted(&self) -> bool {
        self.accepted.load(Ordering::Acquire)
    }
}

#[cfg(target_os = "windows")]
impl TexturePool for SharedPool {
    fn adapter_luid(&self) -> AdapterLuid {
        self.adapter_luid
    }

    fn size(&self) -> PhysicalSize {
        self.size
    }

    fn take_handles(&self) -> Option<SharedHandles> {
        self.handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    fn mark_accepted(&self) {
        self.accepted.store(true, Ordering::Release);
    }

    fn reject(&self, retry: bool) {
        // A retry is the host's device in flux; only "never" is final.
        if !retry {
            self.rejected.store(true, Ordering::Release);
        }
    }
}

/// One renderer target: an offscreen image read back to the CPU, a ring of
/// IOSurfaces handed to the compositor, or a ring of shared D3D12 textures.
struct Target {
    size: PhysicalSize,
    command: vk::CommandBuffer,
    kind: TargetKind,
}

enum TargetKind {
    Readback {
        image: vk::Image,
        image_memory: vk::DeviceMemory,
        image_view: vk::ImageView,
        framebuffer: vk::Framebuffer,
        readback: vk::Buffer,
        readback_memory: vk::DeviceMemory,
    },
    /// Three surfaces, so a surface the compositor still shows is never
    /// rendered into; the renderer picks one that is free.
    #[cfg(target_vendor = "apple")]
    Surface { slots: Vec<SurfaceSlot> },
    /// Three shared textures plus the two exported fences ordering them with
    /// the host's device.
    #[cfg(target_os = "windows")]
    Shared {
        pool: Arc<SharedPool>,
        slots: Vec<SharedSlot>,
        /// Signalled once a frame's writes are submitted; the host waits on
        /// it before drawing the frame.
        produced: vk::Semaphore,
        /// Signalled by the host once a frame left the shared texture; the
        /// renderer waits for it before reusing the slot.
        consumed: vk::Semaphore,
        /// The value the next submitted frame signals.
        next_value: u64,
    },
    /// Three linear DMA-BUF images; the shared `shown` counter is the
    /// `slot + 1` the presenter confirmed on screen, and `cursor` is the
    /// next slot for the round-robin scan.
    #[cfg(target_os = "linux")]
    DmaBuf {
        slots: Vec<DmaBufSlot>,
        shown: Arc<AtomicUsize>,
        cursor: usize,
    },
}

impl Target {
    /// The framebuffer a frame records into: the readback image, or the
    /// surface slot named by `surface`.
    fn framebuffer(&self, surface: Option<usize>) -> Result<vk::Framebuffer, RendererError> {
        #[cfg(not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")))]
        let _ = surface;
        match &self.kind {
            TargetKind::Readback { framebuffer, .. } => Ok(*framebuffer),
            #[cfg(target_vendor = "apple")]
            TargetKind::Surface { slots } => surface
                .and_then(|index| slots.get(index))
                .map(|slot| slot.framebuffer)
                .ok_or_else(|| RendererError("no surface slot was selected".to_owned())),
            #[cfg(target_os = "windows")]
            TargetKind::Shared { slots, .. } => surface
                .and_then(|index| slots.get(index))
                .map(|slot| slot.framebuffer)
                .ok_or_else(|| RendererError("no shared slot was selected".to_owned())),
            #[cfg(target_os = "linux")]
            TargetKind::DmaBuf { slots, .. } => surface
                .and_then(|index| slots.get(index))
                .map(|slot| slot.framebuffer)
                .ok_or_else(|| RendererError("no DMA-BUF slot was selected".to_owned())),
        }
    }

    /// The image a frame is recorded into, for the copy-out of a readback
    /// target.
    fn readback_image(&self) -> Option<(vk::Image, vk::Buffer)> {
        match &self.kind {
            TargetKind::Readback {
                image, readback, ..
            } => Some((*image, *readback)),
            #[cfg(target_vendor = "apple")]
            TargetKind::Surface { .. } => None,
            #[cfg(target_os = "windows")]
            TargetKind::Shared { .. } => None,
            #[cfg(target_os = "linux")]
            TargetKind::DmaBuf { .. } => None,
        }
    }
}

/// How the renderer reaches its presentation memory.
// A renderer holds one mode for its lifetime, so the variant size difference
// is irrelevant here; boxing the stage 2 cache would only add an allocation
// to the owning path.
#[allow(clippy::large_enum_variant)]
enum TargetMode {
    /// Stage 1: the source owns the target and the fence that gates its
    /// submissions.
    Owned {
        delivery: Delivery,
        target: Target,
        fence: vk::Fence,
        /// The surface slot the last `render_surface` filled, so a test can
        /// read exactly that frame back.
        #[cfg(target_vendor = "apple")]
        last_surface: Option<usize>,
    },
    /// Stage 2: the host owns the target pool, and this cache imports its
    /// slots.
    Host(HostTargetsCache),
}

/// The fixed draw state shared by both target models: the render pass and
/// the pipeline recorded into it, plus the triangle's vertex buffer.
#[derive(Clone, Copy)]
pub(crate) struct DrawPipeline {
    pub(crate) render_pass: vk::RenderPass,
    pub(crate) pipeline: vk::Pipeline,
    pub(crate) pipeline_layout: vk::PipelineLayout,
    pub(crate) vertex_buffer: vk::Buffer,
}

/// The renderer: the device, the fixed pipeline and the current target.
pub struct VulkanRenderer {
    // Held only for its drop: the loader must stay loaded until the
    // instance and device below have been destroyed in `Drop`.
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    queue_family: u32,
    /// Linux: whether `VK_EXT_queue_family_foreign` is enabled.
    #[cfg(target_os = "linux")]
    queue_family_foreign: bool,
    command_pool: vk::CommandPool,
    render_pass: vk::RenderPass,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    vertex_buffer: vk::Buffer,
    vertex_memory: vk::DeviceMemory,
    format: vk::Format,
    target_mode: TargetMode,
    #[cfg(target_os = "linux")]
    sync_fd_supported: bool,
    #[cfg(target_os = "linux")]
    image_drm_format_modifier: bool,
    #[cfg(target_os = "linux")]
    dmabuf_modifiers: Vec<u64>,
    #[cfg(target_os = "linux")]
    fence_pending: bool,
    #[cfg(target_os = "linux")]
    pending_sync_semaphore: Option<vk::Semaphore>,
}

impl VulkanRenderer {
    /// Brings up an instance, a device and a CPU-readback target of `size`.
    ///
    /// A zero-sized target has no image; the caller creates the renderer
    /// when the view first reports a non-empty size.
    pub fn new(size: PhysicalSize) -> Result<Self, RendererError> {
        Self::new_with(size, Delivery::Readback)
    }

    /// Brings up an instance, a device and an IOSurface-backed target of
    /// `size`: frames are handed to the host as Metal-backed surfaces with
    /// no CPU copy.
    #[cfg(target_vendor = "apple")]
    pub fn new_surface(size: PhysicalSize) -> Result<Self, RendererError> {
        Self::new_with(size, Delivery::Surface)
    }

    /// Brings up an instance, a device and a shared-D3D12 target of `size`:
    /// frames are handed to the host as shared textures with no CPU copy.
    #[cfg(target_os = "windows")]
    pub fn new_shared(size: PhysicalSize) -> Result<Self, RendererError> {
        Self::new_with(size, Delivery::Shared)
    }

    /// Brings up an instance, a device and a DMA-BUF target of `size`: frames
    /// are handed to the GTK presenter as exported linear Vulkan images with
    /// no CPU copy.
    #[cfg(target_os = "linux")]
    pub fn new_dmabuf(size: PhysicalSize) -> Result<Self, RendererError> {
        Self::new_with(size, Delivery::DmaBuf)
    }

    /// Brings up a DMA-BUF renderer preferring `preferred_format` and the
    /// display-advertised `modifiers` reported by the host.
    #[cfg(target_os = "linux")]
    pub fn new_dmabuf_with_preferences(
        size: PhysicalSize,
        preferred_format: Option<FrameFormat>,
        modifiers: &[u64],
    ) -> Result<Self, RendererError> {
        Self::new_with_preferences(size, Delivery::DmaBuf, preferred_format, modifiers)
    }

    fn new_with(size: PhysicalSize, delivery: Delivery) -> Result<Self, RendererError> {
        Self::new_with_preferences(size, delivery, None, &[])
    }

    fn new_with_preferences(
        size: PhysicalSize,
        delivery: Delivery,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        preferred_dmabuf_format: Option<FrameFormat>,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] dmabuf_preferences: &[u64],
    ) -> Result<Self, RendererError> {
        if size.is_empty() {
            return Err(RendererError("a zero-sized target has no image".to_owned()));
        }

        // SAFETY: as in `vulkan_available`; the entry is kept in the
        // returned value and outlives the instance and device.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| RendererError(format!("no Vulkan loader: {error}")))?;
        let instance = create_instance(&entry)?;
        let mut cleanup = DeviceCleanup::new(instance.clone());

        // SAFETY: `instance` is live and owns every physical device listed.
        let devices =
            unsafe { instance.enumerate_physical_devices() }.map_err(RendererError::from)?;
        let mut selected = None;
        for device in devices {
            if graphics_queue_family(&instance, device).is_err() {
                continue;
            }
            if delivery_requires_linux_dmabuf(delivery)
                && !has_linux_dmabuf_extensions(&instance, device)
            {
                continue;
            }
            #[cfg(target_os = "linux")]
            let preferred = preferred_dmabuf_format;
            #[cfg(not(target_os = "linux"))]
            let preferred = None;
            if let Some(format) = target_format(&instance, device, delivery, preferred) {
                selected = Some((device, format));
                break;
            }
        }
        let (physical_device, format) = selected.ok_or_else(|| {
            RendererError(format!(
                "no Vulkan device with a {delivery:?} colour-attachment target"
            ))
        })?;

        let queue_family = graphics_queue_family(&instance, physical_device)?;
        #[cfg(target_vendor = "apple")]
        let need_apple_metal = delivery == Delivery::Surface;
        #[cfg(not(target_vendor = "apple"))]
        let need_apple_metal = false;
        #[cfg(target_os = "windows")]
        let need_windows_external = delivery == Delivery::Shared;
        #[cfg(not(target_os = "windows"))]
        let need_windows_external = false;
        #[cfg(target_os = "linux")]
        let need_linux_external = delivery == Delivery::DmaBuf;
        #[cfg(not(target_os = "linux"))]
        let need_linux_external = false;
        let enabled_extensions = collect_device_extensions(
            &instance,
            physical_device,
            need_apple_metal,
            need_windows_external,
            need_linux_external,
        )?;
        #[cfg(target_os = "linux")]
        let sync_fd_supported =
            enabled_extensions.sync_fd && sync_fd_exportable(&instance, physical_device);
        #[cfg(target_os = "linux")]
        let image_drm_format_modifier = enabled_extensions.image_drm_format_modifier;
        #[cfg(target_os = "linux")]
        let dmabuf_modifiers = if need_linux_external {
            dmabuf_preferences.to_vec()
        } else {
            Vec::new()
        };
        // SAFETY: the create info names one queue family of the physical
        // device and extensions it advertises.
        let device = create_logical_device(
            &instance,
            physical_device,
            queue_family,
            &enabled_extensions.names,
            false,
        )?;
        cleanup.device = Some(device.clone());
        // SAFETY: the device was just created with this queue family.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let command_pool = create_command_pool(&device, queue_family)?;
        cleanup.command_pool = Some(command_pool);

        let final_layout = match delivery {
            Delivery::Readback => vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            _ => vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        };
        let render_pass = create_render_pass(&device, format, final_layout)?;
        cleanup.render_pass = Some(render_pass);
        let pipeline_layout = create_pipeline_layout(&device)?;
        cleanup.pipeline_layout = Some(pipeline_layout);
        let pipeline = create_pipeline(&device, render_pass, pipeline_layout)?;
        cleanup.pipeline = Some(pipeline);

        let (vertex_buffer, vertex_memory) = upload_vertices(&instance, physical_device, &device)?;
        cleanup.vertex_buffer = Some(vertex_buffer);
        cleanup.vertex_memory = Some(vertex_memory);
        let fence = create_fence(&device)?;

        #[cfg(target_os = "linux")]
        let modifier_flag = image_drm_format_modifier;
        #[cfg(not(target_os = "linux"))]
        let modifier_flag = false;
        #[cfg(target_os = "linux")]
        let modifier_list: &[u64] = &dmabuf_modifiers;
        #[cfg(not(target_os = "linux"))]
        let modifier_list: &[u64] = &[];
        let target = match Target::new(
            &instance,
            physical_device,
            &device,
            command_pool,
            render_pass,
            format,
            size,
            delivery,
            modifier_flag,
            modifier_list,
        ) {
            Ok(target) => target,
            Err(error) => {
                // SAFETY: the fence was created here and no submission uses
                // it.
                unsafe { device.destroy_fence(fence, None) };
                return Err(error);
            }
        };
        cleanup.disarm();

        Ok(Self {
            _entry: entry,
            instance,
            physical_device,
            device,
            queue,
            queue_family,
            #[cfg(target_os = "linux")]
            queue_family_foreign: enabled_extensions.queue_family_foreign,
            command_pool,
            render_pass,
            pipeline_layout,
            pipeline,
            vertex_buffer,
            vertex_memory,
            format,
            target_mode: TargetMode::Owned {
                delivery,
                target,
                fence,
                #[cfg(target_vendor = "apple")]
                last_surface: None,
            },
            #[cfg(target_os = "linux")]
            sync_fd_supported,
            #[cfg(target_os = "linux")]
            image_drm_format_modifier,
            #[cfg(target_os = "linux")]
            dmabuf_modifiers,
            #[cfg(target_os = "linux")]
            fence_pending: false,
            #[cfg(target_os = "linux")]
            pending_sync_semaphore: None,
        })
    }

    /// Brings up a device for host-owned stage 2 targets of `format`.
    ///
    /// No target is allocated here: the renderer imports the slots the
    /// host's [`Targets`](nsh_render::Targets) pool hands out. On macOS the
    /// device enables `VK_EXT_metal_objects` for IOSurface import; on
    /// Windows it enables the external-memory/external-semaphore extensions
    /// and a spec-compliant Vulkan timeline semaphore, and selects the
    /// physical device whose LUID matches `adapter_luid` when one is given.
    pub fn new_for_targets(
        format: FrameFormat,
        adapter_luid: Option<AdapterLuid>,
    ) -> Result<Self, RendererError> {
        let vulkan_format = vk_format_for(format)?;
        // SAFETY: as in `new_with`; the entry outlives the instance below.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| RendererError(format!("no Vulkan loader: {error}")))?;
        let instance = create_instance(&entry)?;
        let mut cleanup = DeviceCleanup::new(instance.clone());

        let physical_device = host_target_physical_device(&instance, vulkan_format, adapter_luid)?;

        let queue_family = graphics_queue_family(&instance, physical_device)?;
        let enabled_extensions = collect_device_extensions(
            &instance,
            physical_device,
            cfg!(target_vendor = "apple"),
            cfg!(target_os = "windows"),
            cfg!(target_os = "linux"),
        )?;
        #[cfg(target_os = "windows")]
        verify_timeline_semaphore(&instance, physical_device)?;
        #[cfg(target_os = "linux")]
        let sync_fd_supported =
            enabled_extensions.sync_fd && sync_fd_exportable(&instance, physical_device);
        #[cfg(target_os = "linux")]
        let image_drm_format_modifier = enabled_extensions.image_drm_format_modifier;
        // Windows imports a D3D12 fence into a timeline semaphore, so the
        // feature is enabled there; macOS needs none.
        let timeline = cfg!(target_os = "windows");
        let device = create_logical_device(
            &instance,
            physical_device,
            queue_family,
            &enabled_extensions.names,
            timeline,
        )?;
        cleanup.device = Some(device.clone());
        // SAFETY: the device was just created with this queue family.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let command_pool = create_command_pool(&device, queue_family)?;
        cleanup.command_pool = Some(command_pool);

        let render_pass = create_render_pass(
            &device,
            vulkan_format,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        )?;
        cleanup.render_pass = Some(render_pass);
        let pipeline_layout = create_pipeline_layout(&device)?;
        cleanup.pipeline_layout = Some(pipeline_layout);
        let pipeline = create_pipeline(&device, render_pass, pipeline_layout)?;
        cleanup.pipeline = Some(pipeline);

        let (vertex_buffer, vertex_memory) = upload_vertices(&instance, physical_device, &device)?;
        cleanup.vertex_buffer = Some(vertex_buffer);
        cleanup.vertex_memory = Some(vertex_memory);
        #[cfg(target_os = "linux")]
        let host = HostTargetsCache::new(
            &instance,
            physical_device,
            &device,
            command_pool,
            vulkan_format,
            queue_family,
            enabled_extensions.queue_family_foreign,
            image_drm_format_modifier,
            sync_fd_supported,
        )?;
        #[cfg(not(target_os = "linux"))]
        let host = HostTargetsCache::new(
            &instance,
            physical_device,
            &device,
            command_pool,
            vulkan_format,
            queue_family,
            false,
            false,
            false,
        )?;
        cleanup.disarm();

        Ok(Self {
            _entry: entry,
            instance,
            physical_device,
            device,
            queue,
            queue_family,
            #[cfg(target_os = "linux")]
            queue_family_foreign: enabled_extensions.queue_family_foreign,
            command_pool,
            render_pass,
            pipeline_layout,
            pipeline,
            vertex_buffer,
            vertex_memory,
            format: vulkan_format,
            target_mode: TargetMode::Host(host),
            #[cfg(target_os = "linux")]
            sync_fd_supported,
            #[cfg(target_os = "linux")]
            image_drm_format_modifier,
            #[cfg(target_os = "linux")]
            dmabuf_modifiers: Vec::new(),
            #[cfg(target_os = "linux")]
            fence_pending: false,
            #[cfg(target_os = "linux")]
            pending_sync_semaphore: None,
        })
    }

    /// The current target's physical size.
    ///
    /// A stage 1 renderer reports its own target's extent; a stage 2
    /// renderer reports the extent of the host pool's last generation.
    pub fn size(&self) -> PhysicalSize {
        match &self.target_mode {
            TargetMode::Owned { target, .. } => target.size,
            TargetMode::Host(host) => host.size(),
        }
    }

    /// The stage 1 target, or an error for a renderer built for host-owned
    /// targets.
    fn staged_target(&self) -> Result<&Target, RendererError> {
        match &self.target_mode {
            TargetMode::Owned { target, .. } => Ok(target),
            TargetMode::Host(_) => Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            )),
        }
    }

    /// Rebuilds the target when the view reports a new size.
    ///
    /// A stage 2 renderer has no target of its own: the host's pool rebuilds
    /// its generations, and the import cache follows `pool_generation`.
    pub fn resize(&mut self, size: PhysicalSize) -> Result<(), RendererError> {
        let TargetMode::Owned {
            delivery,
            target: current,
            ..
        } = &self.target_mode
        else {
            return Ok(());
        };
        let (delivery, current_size) = (*delivery, current.size);
        if size.is_empty() || size == current_size {
            return Ok(());
        }
        // Build the replacement before tearing the old one down, so a
        // failed allocation leaves this renderer with a valid target.
        #[cfg(target_os = "linux")]
        let (modifier_flag, modifier_list) = (
            self.image_drm_format_modifier,
            self.dmabuf_modifiers.clone(),
        );
        #[cfg(not(target_os = "linux"))]
        let (modifier_flag, modifier_list): (bool, Vec<u64>) = (false, Vec::new());
        let target = Target::new(
            &self.instance,
            self.physical_device,
            &self.device,
            self.command_pool,
            self.render_pass,
            self.format,
            size,
            delivery,
            modifier_flag,
            &modifier_list,
        )?;
        #[cfg(target_os = "linux")]
        let fence = match &self.target_mode {
            TargetMode::Owned { fence, .. } => *fence,
            TargetMode::Host(_) => unreachable!("a stage 2 renderer stays stage 2"),
        };
        #[cfg(target_os = "linux")]
        let fence_pending = self.fence_pending;
        if let TargetMode::Owned {
            target: current,
            #[cfg(target_vendor = "apple")]
            last_surface,
            ..
        } = &mut self.target_mode
        {
            // SAFETY: every submit for the old target was waited on, so no
            // command buffer or image is in use.
            unsafe {
                let _ = self.device.device_wait_idle();
            }
            #[cfg(target_os = "linux")]
            if fence_pending {
                // A fence signalled by the previous submission must be reset
                // before it is passed to another vkQueueSubmit.
                // SAFETY: the device is idle and the fence was signalled.
                if let Err(error) = unsafe { self.device.reset_fences(&[fence]) } {
                    // The replacement target was never submitted; destroy it
                    // before returning so it does not leak.
                    // SAFETY: the device is idle and `target` was never used.
                    unsafe { destroy_target(&self.device, self.command_pool, &target) };
                    return Err(RendererError::from(error));
                }
            }
            // SAFETY: every submit for the old target was waited on, so no
            // command buffer or image is in use.
            unsafe {
                destroy_target(&self.device, self.command_pool, current);
            }
            #[cfg(target_os = "linux")]
            {
                self.fence_pending = false;
                if let Some(semaphore) = self.pending_sync_semaphore.take() {
                    // SAFETY: the device is idle above, so no submission
                    // references the semaphore.
                    unsafe { self.device.destroy_semaphore(semaphore, None) };
                }
            }
            *current = target;
            #[cfg(target_vendor = "apple")]
            {
                *last_surface = None;
            }
        }
        Ok(())
    }

    /// Draws one triangle at `angle` and returns tightly packed RGBA8.
    ///
    /// Only a readback renderer has pixels to return; a surface renderer
    /// hands its frame to the compositor instead.
    pub fn render(&mut self, angle: f32) -> Result<Vec<u8>, RendererError> {
        let TargetMode::Owned { delivery, .. } = &self.target_mode else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        if *delivery != Delivery::Readback {
            return Err(RendererError(
                "this renderer delivers surfaces, not CPU pixels".to_owned(),
            ));
        }
        self.wait_pending()?;
        self.record(angle, None, false)?;
        #[cfg(target_os = "linux")]
        let _ = self.submit(false)?;
        #[cfg(not(target_os = "linux"))]
        self.submit()?;
        self.read_pixels()
    }

    /// Draws one triangle at `angle` into a free IOSurface slot and returns
    /// the surface to present.
    ///
    /// A slot the compositor still reads is never rendered into; when every
    /// slot is busy the frame is refused (`Ok(None)`), and the caller skips
    /// this tick rather than tearing a frame that is on screen.
    #[cfg(target_vendor = "apple")]
    pub fn render_surface(&mut self, angle: f32) -> Result<Option<SurfaceFrame>, RendererError> {
        let TargetMode::Owned { delivery, .. } = &self.target_mode else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        if *delivery != Delivery::Surface {
            return Err(RendererError(
                "this renderer copies frames to the CPU, not to an IOSurface".to_owned(),
            ));
        }
        let Some(slot) = self.free_surface_slot() else {
            return Ok(None);
        };
        self.wait_pending()?;
        self.record(angle, Some(slot), false)?;
        self.submit()?;
        if let TargetMode::Owned { last_surface, .. } = &mut self.target_mode {
            *last_surface = Some(slot);
        }
        let target = self.staged_target()?;
        let size = target.size;
        let TargetKind::Surface { slots } = &target.kind else {
            return Err(RendererError(
                "the target is not a surface target".to_owned(),
            ));
        };
        let surface = &slots[slot].surface;
        let ptr = NonNull::new(surface.as_ref() as *const IOSurfaceRef as *mut c_void)
            .ok_or_else(|| RendererError("the IOSurface pointer is null".to_owned()))?;
        Ok(Some(SurfaceFrame { ptr, size }))
    }

    /// The first surface slot the compositor is not reading, if any.
    #[cfg(target_vendor = "apple")]
    fn free_surface_slot(&self) -> Option<usize> {
        let TargetMode::Owned { target, .. } = &self.target_mode else {
            return None;
        };
        let TargetKind::Surface { slots } = &target.kind else {
            return None;
        };
        slots.iter().position(|slot| !slot.surface.is_in_use())
    }

    /// Reads the last presented surface back as tightly packed RGBA8.
    ///
    /// A diagnostic for the headless test: the presentation path itself
    /// never reads the surface back.
    #[cfg(target_vendor = "apple")]
    pub fn surface_pixels(&self) -> Result<Vec<u8>, RendererError> {
        let TargetMode::Owned {
            target,
            last_surface,
            ..
        } = &self.target_mode
        else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        let TargetKind::Surface { slots } = &target.kind else {
            return Err(RendererError(
                "the target is not a surface target".to_owned(),
            ));
        };
        let slot = last_surface
            .and_then(|index| slots.get(index))
            .ok_or_else(|| RendererError("no surface frame was rendered".to_owned()))?;
        let size = target.size;
        let row = slot.surface.bytes_per_row();
        let mut seed = 0_u32;
        let options = IOSurfaceLockOptions::ReadOnly;
        // SAFETY: a live surface owned by this target, locked read-only for
        // the copy and unlocked below.
        let locked = unsafe { slot.surface.lock(options, &mut seed) };
        if locked != 0 {
            return Err(RendererError(format!(
                "IOSurface lock failed with {locked}"
            )));
        }
        let base = slot.surface.base_address().as_ptr().cast::<u8>();
        let mut pixels = vec![0_u8; size.width as usize * size.height as usize * 4];
        let tight = size.width as usize * 4;
        // SAFETY: the lock guarantees `row` readable bytes per row; the base
        // pointer addresses at least `row * height` readable bytes.
        unsafe {
            for (index, target) in pixels.chunks_exact_mut(tight).enumerate() {
                let source = std::slice::from_raw_parts(base.add(index * row), tight);
                target.copy_from_slice(source);
            }
            let unlocked = slot.surface.unlock(options, &mut seed);
            if unlocked != 0 {
                return Err(RendererError(format!(
                    "IOSurface unlock failed with {unlocked}"
                )));
            }
        }
        // The IOSurface is BGRA8; the test asserts in RGBA8.
        rgba8_from(vk::Format::B8G8R8A8_UNORM, &mut pixels)?;
        Ok(pixels)
    }

    /// Draws one triangle at `angle` into a free shared-texture slot and
    /// returns the frame to present.
    ///
    /// A slot the host has not consumed is never rendered into; when every
    /// slot is busy the frame is refused (`Ok(None)`), so a slow display side
    /// defers frames instead of tearing one on screen.
    #[cfg(target_os = "windows")]
    pub fn render_shared(&mut self, angle: f32) -> Result<Option<SharedFrame>, RendererError> {
        let TargetMode::Owned {
            delivery, target, ..
        } = &self.target_mode
        else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        if *delivery != Delivery::Shared {
            return Err(RendererError(
                "this renderer does not deliver shared textures".to_owned(),
            ));
        }
        let TargetKind::Shared { consumed, .. } = &target.kind else {
            return Err(RendererError(
                "the target is not a shared target".to_owned(),
            ));
        };
        // SAFETY: a query on a live timeline semaphore.
        let consumed_value = unsafe { self.device.get_semaphore_counter_value(*consumed) }
            .map_err(RendererError::from)?;
        let (index, value, pool, produced, size) = {
            let TargetMode::Owned { target, .. } = &mut self.target_mode else {
                unreachable!("a stage 1 renderer stays stage 1");
            };
            let TargetKind::Shared {
                pool,
                slots,
                produced,
                next_value,
                ..
            } = &mut target.kind
            else {
                unreachable!("the target was checked as shared above");
            };
            // A slot is reusable once the host consumed the frame that last
            // filled it; a slot that never held one is free.
            let Some(index) = slots
                .iter()
                .position(|slot| slot.last_value == 0 || consumed_value >= slot.last_value)
            else {
                return Ok(None);
            };
            let value = *next_value;
            *next_value += 1;
            (
                index,
                value,
                pool.clone() as Arc<dyn TexturePool>,
                *produced,
                target.size,
            )
        };

        self.wait_pending()?;
        self.record(angle, Some(index), false)?;
        self.submit()?;
        // The frame's writes completed with the fence wait above; signalling
        // the host's fence now is what lets it draw the frame.
        // SAFETY: a live timeline semaphore this renderer owns.
        unsafe {
            self.device
                .signal_semaphore(
                    &vk::SemaphoreSignalInfo::default()
                        .semaphore(produced)
                        .value(value),
                )
                .map_err(RendererError::from)?;
        }
        if let TargetMode::Owned { target, .. } = &mut self.target_mode
            && let TargetKind::Shared { slots, .. } = &mut target.kind
        {
            slots[index].last_value = value;
        }
        Ok(Some(SharedFrame {
            uploaded: false,
            pool,
            slot: index,
            value,
            size,
        }))
    }

    /// Draws one triangle at `angle` into a free DMA-BUF slot and returns the
    /// frame plus the delivery hooks that free and confirm the slot.
    ///
    /// A slot held by an undelivered frame or confirmed as the one on screen
    /// is never rendered into; when every slot is busy the frame is refused
    /// (`Ok(None)`).
    #[cfg(target_os = "linux")]
    pub fn render_dmabuf(&mut self, angle: f32) -> Result<Option<DmaBufHandoff>, RendererError> {
        let TargetMode::Owned { delivery, .. } = &self.target_mode else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        if *delivery != Delivery::DmaBuf {
            return Err(RendererError(
                "this renderer does not deliver DMA-BUF frames".to_owned(),
            ));
        }
        let Some((index, needs_acquire, size, slot_count)) = ({
            let target = self.staged_target()?;
            let TargetKind::DmaBuf {
                slots,
                shown,
                cursor,
            } = &target.kind
            else {
                return Err(RendererError(
                    "the target is not a DMA-BUF target".to_owned(),
                ));
            };
            let shown = shown.load(Ordering::Acquire);
            select_dmabuf_slot(slots.len(), *cursor, shown, |index| {
                slots[index].held.load(Ordering::Acquire)
            })
            .map(|index| (index, slots[index].exported, target.size, slots.len()))
        }) else {
            return Ok(None);
        };
        if let TargetMode::Owned { target, .. } = &mut self.target_mode
            && let TargetKind::DmaBuf { cursor, .. } = &mut target.kind
        {
            *cursor = (index + 1) % slot_count;
        }
        self.wait_pending()?;
        self.record(angle, Some(index), needs_acquire)?;
        let sync_fd = self.submit(true)?;
        let TargetMode::Owned { target, .. } = &mut self.target_mode else {
            unreachable!("a stage 1 renderer stays stage 1");
        };
        let TargetKind::DmaBuf { slots, shown, .. } = &mut target.kind else {
            unreachable!("the target was checked as DMA-BUF above");
        };
        let slot = &mut slots[index];
        // The submission released the image to GENERAL; mark it exported
        // before any fallible frame construction so the next reuse acquires
        // it back from the external consumer.
        slot.exported = true;
        let frame_format = frame_format_for(self.format)?;
        let frame = DmaBufFrame::new(
            size,
            frame_format,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            slot.modifier,
            slot.planes
                .iter()
                .map(|plane| {
                    plane
                        .fd
                        .try_clone()
                        .map(|fd| DmaBufPlane::new(fd, plane.offset, plane.stride))
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| {
                    RendererError(format!("cannot duplicate the DMA-BUF descriptor: {error}"))
                })?,
        )
        .map_err(|error| RendererError(format!("invalid DMA-BUF frame: {error}")))?;
        let frame = match sync_fd {
            Some(sync_fd) => frame.with_sync_fd(sync_fd),
            None => frame,
        };
        slot.held.store(true, Ordering::Release);
        let held = slot.held.clone();
        let shown = shown.clone();
        Ok(Some(DmaBufHandoff {
            frame: Frame::DmaBuf(frame),
            slot: index,
            held: DmaBufHold(Some(held)),
            shown,
        }))
    }

    /// Whether the host refused the shared pool for good (another adapter):
    /// the source reports the failure rather than falling back to readback.
    #[cfg(target_os = "windows")]
    pub fn shared_unsupported(&self) -> bool {
        matches!(
            &self.target_mode,
            TargetMode::Owned { target, .. }
                if matches!(&target.kind, TargetKind::Shared { pool, .. } if pool.unsupported())
        )
    }

    /// Whether the host opened the shared pool: frames reach the screen with
    /// no CPU copy.
    #[cfg(target_os = "windows")]
    pub fn shared_accepted(&self) -> bool {
        matches!(
            &self.target_mode,
            TargetMode::Owned { target, .. }
                if matches!(&target.kind, TargetKind::Shared { pool, .. } if pool.is_accepted())
        )
    }

    /// Waits for a previous explicit-sync submission to finish before the
    /// command buffer is recorded into again, and destroys its semaphore.
    fn wait_pending(&mut self) -> Result<(), RendererError> {
        #[cfg(target_os = "linux")]
        {
            let fence = match &self.target_mode {
                TargetMode::Owned { fence, .. } => *fence,
                TargetMode::Host(_) => return Ok(()),
            };
            if self.fence_pending {
                // SAFETY: `fence` was signalled by this renderer's last
                // submission and is not referenced by another wait.
                unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) }
                    .map_err(RendererError::from)?;
                // SAFETY: the submission completed above.
                unsafe { self.device.reset_fences(&[fence]) }.map_err(RendererError::from)?;
                self.fence_pending = false;
            }
            if let Some(semaphore) = self.pending_sync_semaphore.take() {
                // SAFETY: after the fence wait above (or with no pending
                // fence) no submission references the semaphore.
                unsafe { self.device.destroy_semaphore(semaphore, None) };
            }
        }
        Ok(())
    }

    /// Submits the recorded command buffer and waits for it, returning an
    /// exported `SYNC_FD` when explicit sync is supported and requested.
    #[cfg(target_os = "linux")]
    fn submit(&mut self, export_sync: bool) -> Result<Option<OwnedFd>, RendererError> {
        let TargetMode::Owned { target, fence, .. } = &self.target_mode else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        let command_buffers = [target.command];
        let fence = *fence;
        if export_sync
            && self.sync_fd_supported
            && let Some(semaphore) = create_sync_semaphore(&self.device)
        {
            let signal_semaphores = [semaphore];
            let submit = vk::SubmitInfo::default()
                .command_buffers(&command_buffers)
                .signal_semaphores(&signal_semaphores);
            // SAFETY: the command buffer was recorded and is not in use; the
            // fence was reset after the previous wait, and the semaphore is
            // a live exportable binary semaphore.
            if let Err(error) = unsafe {
                self.device
                    .queue_submit(self.queue, std::slice::from_ref(&submit), fence)
            } {
                // SAFETY: the semaphore was created here and no submission
                // references it.
                unsafe { self.device.destroy_semaphore(semaphore, None) };
                return Err(RendererError::from(error));
            }
            if let Some(sync_fd) = export_sync_semaphore_fd(&self.instance, &self.device, semaphore)
            {
                self.fence_pending = true;
                self.pending_sync_semaphore = Some(semaphore);
                return Ok(Some(sync_fd));
            }
            // Export failed: fall back to synchronously waiting for the
            // fence and report no explicit sync fd.
            // SAFETY: `fence` was signalled by the submission above.
            let waited = unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) };
            if let Err(error) = waited {
                // The wait failed: do not reset the fence or destroy the
                // semaphore while the submission may still reference it.
                // SAFETY: after waiting for idle (or on a lost device) no
                // queued submission can still access the semaphore.
                let _ = unsafe { self.device.device_wait_idle() };
                // SAFETY: no queued work references the semaphore.
                unsafe { self.device.destroy_semaphore(semaphore, None) };
                return Err(RendererError::from(error));
            }
            let reset = unsafe { self.device.reset_fences(&[fence]) };
            // SAFETY: after the fence wait the submission no longer uses
            // the semaphore.
            unsafe { self.device.destroy_semaphore(semaphore, None) };
            reset.map_err(RendererError::from)?;
            return Ok(None);
        }
        let submit = vk::SubmitInfo::default().command_buffers(&command_buffers);
        // SAFETY: the command buffer was recorded and is not in use; the
        // fence was reset after the previous wait.
        unsafe {
            self.device
                .queue_submit(self.queue, std::slice::from_ref(&submit), fence)
                .map_err(RendererError::from)?;
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(RendererError::from)?;
            self.device
                .reset_fences(&[fence])
                .map_err(RendererError::from)?;
        }
        Ok(None)
    }

    /// Submits the recorded command buffer and waits for it.
    #[cfg(not(target_os = "linux"))]
    fn submit(&mut self) -> Result<(), RendererError> {
        let TargetMode::Owned { target, fence, .. } = &self.target_mode else {
            return Err(RendererError(
                "this renderer draws into host-owned targets".to_owned(),
            ));
        };
        let command_buffers = [target.command];
        let submit = vk::SubmitInfo::default().command_buffers(&command_buffers);
        // SAFETY: the command buffer was recorded and is not in use; the
        // fence was reset after the previous wait.
        unsafe {
            self.device
                .queue_submit(self.queue, std::slice::from_ref(&submit), *fence)
                .map_err(RendererError::from)?;
            self.device
                .wait_for_fences(&[*fence], true, u64::MAX)
                .map_err(RendererError::from)?;
            self.device
                .reset_fences(&[*fence])
                .map_err(RendererError::from)?;
        }
        Ok(())
    }

    /// Records the frame into the current command buffer.
    ///
    /// `surface` names the IOSurface or DMA-BUF slot the frame renders
    /// into; a readback target ignores it and copies the image out instead.
    /// `acquire_external` emits the acquire barrier for a DMA-BUF slot being
    /// reused after a previous frame released it to the external consumer.
    fn record(
        &self,
        angle: f32,
        surface: Option<usize>,
        acquire_external: bool,
    ) -> Result<(), RendererError> {
        let target = self.staged_target()?;
        let size = target.size;
        let (width, height) = (size.width, size.height);
        let command = target.command;
        let framebuffer = target.framebuffer(surface)?;
        let readback = target.readback_image();
        let draw = self.draw_pipeline();
        #[cfg(target_os = "linux")]
        let dmabuf_image = match &target.kind {
            TargetKind::DmaBuf { slots, .. } => surface
                .and_then(|index| slots.get(index))
                .map(|slot| slot.image),
            _ => None,
        };
        #[cfg(not(target_os = "linux"))]
        let _ = acquire_external;

        record_triangle_pass_with(
            &self.device,
            command,
            draw,
            framebuffer,
            size,
            angle,
            |device, command| {
                #[cfg(target_os = "linux")]
                if acquire_external && let Some(image) = dmabuf_image {
                    emit_dmabuf_acquire_barrier(
                        device,
                        command,
                        image,
                        self.queue_family,
                        self.queue_family_foreign,
                    );
                }
                #[cfg(not(target_os = "linux"))]
                let _ = (device, command);
            },
        )?;

        // A surface frame is shown straight from the image; only the
        // readback target copies it into a host-visible buffer.
        if let Some((image, buffer)) = readback {
            // SAFETY: the command buffer is still recording, and every handle
            // named here belongs to this device and outlives the submission,
            // which is waited on before the frame is returned.
            unsafe {
                // The render pass leaves the image in TRANSFER_SRC_OPTIMAL;
                // this copies it into the host-visible buffer.
                let region = vk::BufferImageCopy::default()
                    .buffer_offset(0)
                    .buffer_row_length(0)
                    .buffer_image_height(0)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .mip_level(0)
                            .base_array_layer(0)
                            .layer_count(1),
                    )
                    .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                    .image_extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    });
                self.device.cmd_copy_image_to_buffer(
                    command,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buffer,
                    std::slice::from_ref(&region),
                );

                // Make the copy visible to the host read after the fence.
                let barrier = vk::BufferMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .buffer(buffer)
                    .offset(0)
                    .size(vk::WHOLE_SIZE);
                self.device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[],
                    std::slice::from_ref(&barrier),
                    &[],
                );
                self.device
                    .end_command_buffer(command)
                    .map_err(RendererError::from)?;
            }
        } else {
            #[cfg(target_os = "linux")]
            if let Some(image) = dmabuf_image {
                emit_dmabuf_release_barrier(
                    &self.device,
                    command,
                    image,
                    self.queue_family,
                    self.queue_family_foreign,
                );
            }
            // SAFETY: the command buffer is recording.
            unsafe {
                self.device
                    .end_command_buffer(command)
                    .map_err(RendererError::from)?;
            }
        }
        Ok(())
    }

    /// The fixed draw state both target models record with.
    fn draw_pipeline(&self) -> DrawPipeline {
        DrawPipeline {
            render_pass: self.render_pass,
            pipeline: self.pipeline,
            pipeline_layout: self.pipeline_layout,
            vertex_buffer: self.vertex_buffer,
        }
    }

    /// Copies the image's pixels out of the readback buffer and returns
    /// them as RGBA8.
    #[allow(irrefutable_let_patterns)] // one target kind off Apple
    fn read_pixels(&self) -> Result<Vec<u8>, RendererError> {
        let target = self.staged_target()?;
        let TargetKind::Readback {
            readback_memory, ..
        } = &target.kind
        else {
            return Err(RendererError(
                "the target has no CPU readback buffer".to_owned(),
            ));
        };
        let size = target.size;
        let bytes = size.width as usize * size.height as usize * 4;
        let mut pixels = vec![0u8; bytes];

        // SAFETY: the buffer is host-visible and coherent, the fence wait
        // completed before this call, and the mapping is unmapped before
        // the buffer is next used.
        unsafe {
            let pointer = self
                .device
                .map_memory(
                    *readback_memory,
                    0,
                    bytes as u64,
                    vk::MemoryMapFlags::empty(),
                )
                .map_err(RendererError::from)?;
            std::ptr::copy_nonoverlapping(pointer.cast::<u8>(), pixels.as_mut_ptr(), bytes);
            self.device.unmap_memory(*readback_memory);
        }

        rgba8_from(self.format, &mut pixels)?;
        Ok(pixels)
    }

    /// Draws one triangle at `angle` into an acquired host-owned target and
    /// returns the completion to submit with it.
    ///
    /// The slot's platform object is imported once per
    /// `(pool_generation, slot_index)`; a new pool generation waits for the
    /// device to idle and drops the previous generation's imports. On macOS
    /// the submission is waited on here and reported ready; on Windows the
    /// host's produced fence is signalled and its value reported, so the
    /// presentation side waits on the GPU.
    pub fn render_host_target(
        &mut self,
        target: &mut AcquiredTarget,
        angle: f32,
    ) -> Result<TargetCompletion, RendererError> {
        let draw = self.draw_pipeline();
        let TargetMode::Host(cache) = &mut self.target_mode else {
            return Err(RendererError(
                "this renderer owns its target; it cannot draw into a host pool".to_owned(),
            ));
        };
        // A new generation tears the previous imports down after the device
        // idles; the same generation is a cache hit.
        cache.prepare_generation(&self.device, target.pool_generation(), target.size())?;
        let slot = target.slot_index();
        let size = target.size();
        if size.is_empty() {
            return Err(RendererError("the host granted an empty target".to_owned()));
        }
        // The handle is valid only for this render pass; import on a miss
        // and read the produced value a Windows lease carries.
        let signal_value = {
            let handle = target.handle();
            match handle {
                #[cfg(target_vendor = "apple")]
                TargetHandle::IoSurface(surface) => {
                    cache.ensure_apple_slot(&self.device, self.render_pass, slot, size, surface)?;
                    None
                }
                #[cfg(target_os = "windows")]
                TargetHandle::SharedD3d12 {
                    texture_handle,
                    produced_fence,
                    next_fence_value,
                    ..
                } => {
                    cache.ensure_windows_slot(
                        &self.device,
                        self.render_pass,
                        slot,
                        size,
                        texture_handle,
                        produced_fence,
                    )?;
                    Some(next_fence_value)
                }
                #[cfg(target_os = "linux")]
                TargetHandle::DmaBuf {
                    planes,
                    plane_count,
                    modifier,
                } => {
                    cache.ensure_linux_slot(
                        &self.device,
                        self.render_pass,
                        slot,
                        size,
                        &planes,
                        plane_count,
                        modifier,
                    )?;
                    None
                }
                _ => {
                    return Err(RendererError(
                        "the host granted a target handle this renderer cannot import".to_owned(),
                    ));
                }
            }
        };
        cache.record_and_submit(&self.device, self.queue, draw, slot, angle, signal_value)
    }

    /// Rebuilds the stage 2 render pass and pipeline when the host grants a
    /// different texel format, after waiting for the device to idle.
    ///
    /// The replacement pair is built first, so a failure leaves the old pair
    /// and its imports intact.
    pub fn ensure_target_format(&mut self, format: FrameFormat) -> Result<(), RendererError> {
        let vulkan_format = vk_format_for(format)?;
        if vulkan_format == self.format {
            return Ok(());
        }
        if !matches!(&self.target_mode, TargetMode::Host(_)) {
            return Err(RendererError(
                "this renderer owns its target; its format is fixed".to_owned(),
            ));
        }
        let render_pass = create_render_pass(
            &self.device,
            vulkan_format,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        )?;
        let pipeline = match create_pipeline(&self.device, render_pass, self.pipeline_layout) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                // SAFETY: the new render pass was created here and nothing
                // uses it.
                unsafe { self.device.destroy_render_pass(render_pass, None) };
                return Err(error);
            }
        };
        // SAFETY: no submission references the old pair after the device
        // idles, and the cache drops its framebuffers before the render pass
        // they were built from.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        if let TargetMode::Host(cache) = &mut self.target_mode {
            cache.switch_format(&self.device, vulkan_format);
        }
        // SAFETY: the old pair is unused after the wait above.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_render_pass(self.render_pass, None);
        }
        self.render_pass = render_pass;
        self.pipeline = pipeline;
        self.format = vulkan_format;
        Ok(())
    }
}

impl Drop for VulkanRenderer {
    fn drop(&mut self) {
        // SAFETY: all submits were waited on, so no work references these
        // handles; they were all created by this device and instance. The
        // loader field is dropped after this function, so the entry points
        // stay valid throughout.
        unsafe {
            let _ = self.device.device_wait_idle();
            // The host-target imports reference the render pass and pipeline
            // below, so the cache is torn down first.
            match &mut self.target_mode {
                TargetMode::Owned { target, fence, .. } => {
                    destroy_target(&self.device, self.command_pool, target);
                    self.device.destroy_fence(*fence, None);
                }
                TargetMode::Host(cache) => {
                    cache.destroy(&self.device, self.command_pool);
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(semaphore) = self.pending_sync_semaphore.take() {
                // SAFETY: device_wait_idle above guaranteed no submission
                // references the semaphore.
                self.device.destroy_semaphore(semaphore, None);
            }
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_buffer(self.vertex_buffer, None);
            self.device.free_memory(self.vertex_memory, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl Target {
    /// Allocates the command buffer and the target resources for one size:
    /// an offscreen image with a readback buffer, or three IOSurface slots.
    // The parameters are the Vulkan objects a target is built from plus the
    // extent and delivery mode; grouping them would only rename the list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        command_pool: vk::CommandPool,
        render_pass: vk::RenderPass,
        format: vk::Format,
        size: PhysicalSize,
        delivery: Delivery,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        image_drm_format_modifier: bool,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] dmabuf_modifiers: &[u64],
    ) -> Result<Self, RendererError> {
        let extent = vk::Extent3D {
            width: size.width,
            height: size.height,
            depth: 1,
        };
        let command = allocate_command_buffer(device, command_pool)?;

        let kind = match (|| -> Result<TargetKind, RendererError> {
            Ok(match delivery {
                Delivery::Readback => {
                    let (image, image_memory) = create_image(
                        instance,
                        physical_device,
                        device,
                        extent,
                        format,
                        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                    )?;
                    let subresource = vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .base_mip_level(0)
                        .level_count(1)
                        .base_array_layer(0)
                        .layer_count(1);
                    let view_info = vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(subresource);
                    // SAFETY: the image is live and was created for this view type.
                    let image_view = match unsafe { device.create_image_view(&view_info, None) } {
                        Ok(view) => view,
                        Err(error) => {
                            // SAFETY: the image owns no other references.
                            unsafe {
                                device.destroy_image(image, None);
                                device.free_memory(image_memory, None);
                            }
                            return Err(RendererError::from(error));
                        }
                    };

                    let attachments = [image_view];
                    let framebuffer_info = vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachments(&attachments)
                        .width(size.width)
                        .height(size.height)
                        .layers(1);
                    // SAFETY: the attachment matches the render pass's only
                    // attachment.
                    let framebuffer =
                        match unsafe { device.create_framebuffer(&framebuffer_info, None) } {
                            Ok(framebuffer) => framebuffer,
                            Err(error) => {
                                // SAFETY: created here and unused.
                                unsafe {
                                    device.destroy_image_view(image_view, None);
                                    device.destroy_image(image, None);
                                    device.free_memory(image_memory, None);
                                }
                                return Err(RendererError::from(error));
                            }
                        };

                    let bytes = size.width as u64 * size.height as u64 * 4;
                    let (readback, readback_memory) = match create_buffer(
                        instance,
                        physical_device,
                        device,
                        bytes,
                        vk::BufferUsageFlags::TRANSFER_DST,
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    ) {
                        Ok(buffer) => buffer,
                        Err(error) => {
                            // SAFETY: created here and unused.
                            unsafe {
                                device.destroy_framebuffer(framebuffer, None);
                                device.destroy_image_view(image_view, None);
                                device.destroy_image(image, None);
                                device.free_memory(image_memory, None);
                            }
                            return Err(error);
                        }
                    };
                    TargetKind::Readback {
                        image,
                        image_memory,
                        image_view,
                        framebuffer,
                        readback,
                        readback_memory,
                    }
                }
                #[cfg(target_vendor = "apple")]
                Delivery::Surface => {
                    let mut slots = Vec::with_capacity(3);
                    for _ in 0..3 {
                        match SurfaceSlot::new(
                            instance,
                            physical_device,
                            device,
                            render_pass,
                            extent,
                            format,
                            size,
                        ) {
                            Ok(slot) => slots.push(slot),
                            Err(error) => {
                                for slot in &slots {
                                    // SAFETY: created here and unused.
                                    unsafe {
                                        device.destroy_framebuffer(slot.framebuffer, None);
                                        device.destroy_image_view(slot.image_view, None);
                                        device.destroy_image(slot.image, None);
                                        device.free_memory(slot.image_memory, None);
                                    }
                                }
                                return Err(error);
                            }
                        }
                    }
                    TargetKind::Surface { slots }
                }
                #[cfg(target_os = "windows")]
                Delivery::Shared => create_shared_target(
                    instance,
                    physical_device,
                    device,
                    render_pass,
                    extent,
                    format,
                    size,
                )?,
                #[cfg(target_os = "linux")]
                Delivery::DmaBuf => create_dmabuf_target(
                    instance,
                    physical_device,
                    device,
                    render_pass,
                    extent,
                    format,
                    size,
                    image_drm_format_modifier,
                    dmabuf_modifiers,
                )?,
            })
        })() {
            Ok(kind) => kind,
            Err(error) => {
                // SAFETY: the command buffer was allocated here and is
                // unused; the pool owns it.
                unsafe { device.free_command_buffers(command_pool, &[command]) };
                return Err(error);
            }
        };

        Ok(Self {
            size,
            command,
            kind,
        })
    }
}

/// Allocates one primary command buffer from `command_pool`.
fn allocate_command_buffer(
    device: &ash::Device,
    command_pool: vk::CommandPool,
) -> Result<vk::CommandBuffer, RendererError> {
    let command_info = vk::CommandBufferAllocateInfo::default()
        .command_pool(command_pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    // SAFETY: the pool belongs to this device and has room for one primary
    // buffer.
    let command =
        unsafe { device.allocate_command_buffers(&command_info) }.map_err(RendererError::from)?;
    Ok(command[0])
}

/// Resets `command`, begins recording, and records one triangle pass into
/// `framebuffer`.
///
/// The command buffer is left recording with the render pass ended, so the
/// caller can append its own work (a readback copy) and end the buffer. A
/// target's command buffer is never recorded for a second submission until
/// the previous one has been waited on.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn record_triangle_pass(
    device: &ash::Device,
    command: vk::CommandBuffer,
    draw: DrawPipeline,
    framebuffer: vk::Framebuffer,
    size: PhysicalSize,
    angle: f32,
) -> Result<(), RendererError> {
    record_triangle_pass_with(device, command, draw, framebuffer, size, angle, |_, _| {})
}

/// [`record_triangle_pass`] with a hook that records work between beginning
/// the command buffer and starting the render pass (an external-memory
/// acquire barrier, for example).
pub(crate) fn record_triangle_pass_with(
    device: &ash::Device,
    command: vk::CommandBuffer,
    draw: DrawPipeline,
    framebuffer: vk::Framebuffer,
    size: PhysicalSize,
    angle: f32,
    before_pass: impl FnOnce(&ash::Device, vk::CommandBuffer),
) -> Result<(), RendererError> {
    let (width, height) = (size.width, size.height);

    // SAFETY: the command buffer is not recording; the pool was created with
    // `RESET_COMMAND_BUFFER` and the previous submission completed.
    unsafe {
        device
            .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
            .map_err(RendererError::from)?;
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        device
            .begin_command_buffer(command, &begin)
            .map_err(RendererError::from)?;
    }
    before_pass(device, command);

    let clear_values = [vk::ClearValue {
        color: vk::ClearColorValue {
            float32: CLEAR_COLOR,
        },
    }];
    let render_area = vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D { width, height },
    };
    let render_pass = vk::RenderPassBeginInfo::default()
        .render_pass(draw.render_pass)
        .framebuffer(framebuffer)
        .render_area(render_area)
        .clear_values(&clear_values);
    let viewport = vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: width as f32,
        height: height as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    };
    let push_constants = angle.to_ne_bytes();

    // SAFETY: the command buffer is recording, and every handle named here
    // belongs to the same device and outlives the submission.
    unsafe {
        device.cmd_begin_render_pass(command, &render_pass, vk::SubpassContents::INLINE);
        device.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, draw.pipeline);
        device.cmd_set_viewport(command, 0, std::slice::from_ref(&viewport));
        device.cmd_set_scissor(command, 0, std::slice::from_ref(&render_area));
        device.cmd_bind_vertex_buffers(command, 0, &[draw.vertex_buffer], &[0]);
        device.cmd_push_constants(
            command,
            draw.pipeline_layout,
            vk::ShaderStageFlags::VERTEX,
            0,
            &push_constants,
        );
        device.cmd_draw(command, 3, 1, 0, 0);
        device.cmd_end_render_pass(command);
    }
    Ok(())
}

#[cfg(target_vendor = "apple")]
impl SurfaceSlot {
    /// Creates one IOSurface and the MoltenVK image that aliases it.
    fn new(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        render_pass: vk::RenderPass,
        extent: vk::Extent3D,
        format: vk::Format,
        size: PhysicalSize,
    ) -> Result<Self, RendererError> {
        let surface = create_surface(size)?;
        let (image, image_memory) = create_surface_image(
            instance,
            physical_device,
            device,
            extent,
            format,
            vk::ImageUsageFlags::COLOR_ATTACHMENT,
            &surface,
        )?;
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(0)
            .level_count(1)
            .base_array_layer(0)
            .layer_count(1);
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(subresource);
        // SAFETY: the image is live and was created for this view type.
        let image_view = match unsafe { device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                // SAFETY: the image and memory were created here and are
                // unused.
                unsafe {
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        let attachments = [image_view];
        let framebuffer_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&attachments)
            .width(size.width)
            .height(size.height)
            .layers(1);
        // SAFETY: the attachment matches the render pass's only attachment.
        let framebuffer = match unsafe { device.create_framebuffer(&framebuffer_info, None) } {
            Ok(framebuffer) => framebuffer,
            Err(error) => {
                // SAFETY: created here and unused.
                unsafe {
                    device.destroy_image_view(image_view, None);
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        Ok(Self {
            surface,
            image,
            image_memory,
            image_view,
            framebuffer,
        })
    }
}

/// Reorders a readback buffer in place into tightly packed RGBA8.
///
/// The image is created in RGBA8 when the device supports it, which MoltenVK
/// does; BGRA8 is the fallback and needs the red and blue channels swapped.
pub fn rgba8_from(format: vk::Format, pixels: &mut [u8]) -> Result<(), RendererError> {
    match format {
        vk::Format::R8G8B8A8_UNORM => Ok(()),
        vk::Format::B8G8R8A8_UNORM => {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            Ok(())
        }
        other => Err(RendererError(format!(
            "the offscreen image came back as Vulkan format {}, which has no RGBA8 conversion",
            other.as_raw()
        ))),
    }
}

/// The target format for a delivery mode: RGBA8 (preferred) or BGRA8 when
/// the frame is read back, BGRA8 when it is an IOSurface the compositor
/// shows.
fn target_format(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    delivery: Delivery,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] preferred_dmabuf: Option<
        FrameFormat,
    >,
) -> Option<vk::Format> {
    #[cfg(not(target_os = "linux"))]
    let _ = preferred_dmabuf;
    match delivery {
        Delivery::Readback => graphics_format(instance, physical_device),
        #[cfg(target_vendor = "apple")]
        Delivery::Surface => surface_format(instance, physical_device),
        // A shared D3D12 texture is RGBA8 and D2D reads it directly.
        #[cfg(target_os = "windows")]
        Delivery::Shared => graphics_format(instance, physical_device),
        #[cfg(target_os = "linux")]
        Delivery::DmaBuf => dmabuf_format(instance, physical_device, preferred_dmabuf),
    }
}

/// Whether `format` is exportable as a linear DMA-BUF image on this device.
#[cfg(target_os = "linux")]
fn dmabuf_format_supported(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
) -> bool {
    // SAFETY: `physical_device` belongs to `instance`.
    let api_version =
        unsafe { instance.get_physical_device_properties(physical_device) }.api_version;
    if api_version < vk::API_VERSION_1_1 {
        return false;
    }
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .push_next(&mut external);
    let mut properties = vk::ExternalImageFormatProperties::default();
    let mut out = vk::ImageFormatProperties2::default().push_next(&mut properties);
    // SAFETY: `physical_device` belongs to `instance` and both chained
    // structures are fully initialised.
    unsafe {
        instance.get_physical_device_image_format_properties2(physical_device, &info, &mut out)
    }
    .is_ok()
        && properties
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        && properties
            .external_memory_properties
            .compatible_handle_types
            .contains(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
}

/// The DMA-BUF presentation format: the display's preferred SDR format when
/// exportable, else RGBA8/BGRA8; linear tiling exportable through
/// `VK_EXT_external_memory_dma_buf`.
#[cfg(target_os = "linux")]
fn dmabuf_format(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    preferred: Option<FrameFormat>,
) -> Option<vk::Format> {
    let preferred_format = match preferred {
        Some(FrameFormat::Bgra8) => vk::Format::B8G8R8A8_UNORM,
        _ => vk::Format::R8G8B8A8_UNORM,
    };
    let alternate = if preferred_format == vk::Format::R8G8B8A8_UNORM {
        vk::Format::B8G8R8A8_UNORM
    } else {
        vk::Format::R8G8B8A8_UNORM
    };
    [preferred_format, alternate]
        .into_iter()
        .find(|format| dmabuf_format_supported(instance, physical_device, *format))
}

/// The IOSurface presentation format: BGRA8, the layout Core Animation
/// composites and the one MoltenVK imports from an IOSurface.
#[cfg(target_vendor = "apple")]
fn surface_format(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Option<vk::Format> {
    let format = vk::Format::B8G8R8A8_UNORM;
    // SAFETY: `physical_device` belongs to `instance`.
    let properties =
        unsafe { instance.get_physical_device_format_properties(physical_device, format) };
    properties
        .optimal_tiling_features
        .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
        .then_some(format)
}

/// Creates a BGRA8, sRGB-tagged IOSurface of `size`, with the row stride
/// IOSurface requires.
#[cfg(target_vendor = "apple")]
fn create_surface(size: PhysicalSize) -> Result<CFRetained<IOSurfaceRef>, RendererError> {
    let width = size.width as usize;
    let height = size.height as usize;
    // SAFETY: IOSurface's property keys and alignment function.
    let (keys, row) = unsafe {
        (
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ],
            IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, width * 4),
        )
    };
    let numbers = [
        CFNumber::new_i64(width as i64),
        CFNumber::new_i64(height as i64),
        CFNumber::new_i32(4),
        CFNumber::new_i64(row as i64),
        CFNumber::new_i32(IOSURFACE_BGRA),
    ];
    let values: Vec<&CFType> = numbers.iter().map(|number| number.as_ref()).collect();
    let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: the dictionary holds IOSurface properties with CFNumber values.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }.ok_or_else(|| {
        RendererError(format!(
            "IOSurfaceCreate failed for {}x{size:?}",
            size.width
        ))
    })?;
    // The window server converts these sRGB pixels to the display on the GPU.
    let srgb = CFString::from_static_str("kCGColorSpaceSRGB");
    // SAFETY: the sRGB name is a valid IOSurface color-space value.
    unsafe { surface.set_value(kIOSurfaceColorSpace, srgb.as_ref()) };
    Ok(surface)
}

/// Creates a MoltenVK image aliasing `surface` and binds its memory.
///
/// MoltenVK keeps the IOSurface as the image's backing store; the memory
/// allocation below satisfies the Vulkan image/bind contract without
/// changing what the image points at. The image and the surface must agree
/// on extent, element size and format, or the import is undefined; the
/// surface above is built to match the image exactly.
#[cfg(target_vendor = "apple")]
fn create_surface_image(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    extent: vk::Extent3D,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    surface: &CFRetained<IOSurfaceRef>,
) -> Result<(vk::Image, vk::DeviceMemory), RendererError> {
    let io_surface = surface.as_ref() as *const IOSurfaceRef as *mut c_void as vk::IOSurfaceRef;
    create_surface_image_from_raw(
        instance,
        physical_device,
        device,
        extent,
        format,
        usage,
        io_surface,
    )
}

/// Creates a MoltenVK image aliasing the raw `IOSurfaceRef` `io_surface`.
///
/// Both the stage 1 surface pool (which owns a `CFRetained<IOSurfaceRef>`)
/// and the stage 2 host-target cache (which receives a borrowed pointer from
/// [`TargetHandle::IoSurface`]) import through this one helper, so the two
/// paths cannot drift on usage flags, handle type or memory selection.
///
/// The caller guarantees `io_surface` is live for the image's lifetime and
/// agrees with `extent` and `format`; neither the image nor this helper
/// retains or releases it.
#[cfg(target_vendor = "apple")]
pub(crate) fn create_surface_image_from_raw(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    extent: vk::Extent3D,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    io_surface: vk::IOSurfaceRef,
) -> Result<(vk::Image, vk::DeviceMemory), RendererError> {
    let mut import = vk::ImportMetalIOSurfaceInfoEXT::default().io_surface(io_surface);
    let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(
        vk::ExternalMemoryHandleTypeFlags::from_raw(MTLHEAP_HANDLE_TYPE),
    );
    let create_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut import)
        .push_next(&mut external);
    // SAFETY: the create info is fully initialised and the IOSurface matches
    // its format and extent; the entry names the Metal heap handle type.
    let image = unsafe { device.create_image(&create_info, None) }.map_err(RendererError::from)?;
    // SAFETY: the image was just created by this device.
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let memory_type = match find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    ) {
        Ok(memory_type) => memory_type,
        Err(error) => {
            // SAFETY: the image was created here and owns no memory yet.
            unsafe { device.destroy_image(image, None) };
            return Err(error);
        }
    };
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type)
        .push_next(&mut dedicated);
    // SAFETY: the requirements came from this image and the type was picked
    // from the device's own memory types.
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: the image was created here and owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(RendererError::from(error));
        }
    };
    // SAFETY: the allocation satisfies the image's requirements.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: destroy the image before freeing its memory.
        unsafe {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        return Err(RendererError::from(error));
    }
    Ok((image, memory))
}

/// `VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D12_RESOURCE_BIT`: the image memory is
/// a shareable D3D12 resource the window's D3D11 device opens.
#[cfg(target_os = "windows")]
pub(crate) const D3D12_RESOURCE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE;

/// The adapter's LUID, from the device's `VkPhysicalDeviceIDProperties`:
/// the identity the window's DXGI adapter reports too.
#[cfg(target_os = "windows")]
fn shared_adapter_luid(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<AdapterLuid, RendererError> {
    let mut identifier = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut identifier);
    // SAFETY: the physical device belongs to the instance and the chain is
    // fully initialised.
    unsafe { instance.get_physical_device_properties2(physical_device, &mut properties) };
    if identifier.device_luid_valid == 0 {
        return Err(RendererError(
            "the Vulkan device reports no LUID: a shared texture cannot be matched to the \
             window's adapter"
                .to_owned(),
        ));
    }
    let low = u32::from_ne_bytes([
        identifier.device_luid[0],
        identifier.device_luid[1],
        identifier.device_luid[2],
        identifier.device_luid[3],
    ]);
    let high = u32::from_ne_bytes([
        identifier.device_luid[4],
        identifier.device_luid[5],
        identifier.device_luid[6],
        identifier.device_luid[7],
    ]);
    Ok(AdapterLuid::new(high, low))
}

/// Creates a timeline semaphore, the Vulkan object a D3D12 fence exports
/// from.
#[cfg(target_os = "windows")]
pub(crate) fn create_timeline_semaphore(
    device: &ash::Device,
) -> Result<vk::Semaphore, RendererError> {
    let mut timeline = vk::SemaphoreTypeCreateInfo::default()
        .semaphore_type(vk::SemaphoreType::TIMELINE)
        .initial_value(0);
    let create_info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline);
    // SAFETY: the create info names a timeline semaphore and is fully
    // initialised.
    unsafe { device.create_semaphore(&create_info, None) }.map_err(RendererError::from)
}

/// Exports a timeline semaphore as a D3D12 fence NT handle.
#[cfg(target_os = "windows")]
fn export_semaphore_handle(
    instance: &ash::Instance,
    device: &ash::Device,
    semaphore: vk::Semaphore,
) -> Result<vk::HANDLE, RendererError> {
    let win32 = ash::khr::external_semaphore_win32::Device::new(instance, device);
    let info = vk::SemaphoreGetWin32HandleInfoKHR::default()
        .semaphore(semaphore)
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE);
    // SAFETY: a live timeline semaphore this renderer owns, exported as a
    // D3D12 fence, which is what a timeline semaphore's D3D12 handle is.
    unsafe { win32.get_semaphore_win32_handle(&info) }.map_err(RendererError::from)
}

/// Creates one RGBA8 image whose memory is a shareable D3D12 resource.
#[cfg(target_os = "windows")]
fn create_shared_image(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    extent: vk::Extent3D,
    format: vk::Format,
) -> Result<(vk::Image, vk::DeviceMemory), RendererError> {
    let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(D3D12_RESOURCE);
    let create_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external);
    // SAFETY: the create info is fully initialised and names the D3D12
    // resource handle type.
    let image = unsafe { device.create_image(&create_info, None) }.map_err(RendererError::from)?;
    // SAFETY: the image was just created by this device.
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let memory_type = match find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    ) {
        Ok(memory_type) => memory_type,
        Err(error) => {
            // SAFETY: the image was created here and owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(error);
        }
    };
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(D3D12_RESOURCE);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type)
        .push_next(&mut dedicated)
        .push_next(&mut export);
    // SAFETY: the requirements came from this image, the type from the
    // device, and the allocation is dedicated and exportable.
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: the image was created here and owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(RendererError::from(error));
        }
    };
    // SAFETY: the allocation satisfies the image's requirements.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: destroy the image before freeing its memory.
        unsafe {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        return Err(RendererError::from(error));
    }
    Ok((image, memory))
}

#[cfg(target_os = "linux")]
impl DmaBufSlot {
    /// Creates one external-memory image, exports its DMA-BUF plane
    /// descriptors and builds its framebuffer. A failure frees whatever this
    /// slot created.
    #[allow(clippy::too_many_arguments)]
    fn new(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        render_pass: vk::RenderPass,
        extent: vk::Extent3D,
        format: vk::Format,
        size: PhysicalSize,
        image_drm_format_modifier: bool,
        modifiers: &[u64],
    ) -> Result<Self, RendererError> {
        let (image, image_memory, modifier, planes) = create_dmabuf_image(
            instance,
            physical_device,
            device,
            extent,
            format,
            image_drm_format_modifier,
            modifiers,
        )?;
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(0)
            .level_count(1)
            .base_array_layer(0)
            .layer_count(1);
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(subresource);
        // SAFETY: the image is live and was created for this view type.
        let image_view = match unsafe { device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                // SAFETY: both objects were created here and are unused.
                unsafe {
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        let attachments = [image_view];
        let framebuffer_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&attachments)
            .width(size.width)
            .height(size.height)
            .layers(1);
        // SAFETY: the attachment matches the render pass's only attachment.
        let framebuffer = match unsafe { device.create_framebuffer(&framebuffer_info, None) } {
            Ok(framebuffer) => framebuffer,
            Err(error) => {
                // SAFETY: created here and unused.
                unsafe {
                    device.destroy_image_view(image_view, None);
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        Ok(Self {
            image,
            image_memory,
            image_view,
            framebuffer,
            planes,
            modifier,
            held: Arc::new(AtomicBool::new(false)),
            exported: false,
        })
    }
}

/// One selected DRM format modifier and its plane count.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct ExampleModifier {
    modifier: u64,
    plane_count: u32,
}

/// Queries the driver's exportable modifiers for `format` and intersects
/// them with the display-advertised list, preferring non-linear ones.
#[cfg(target_os = "linux")]
fn select_dmabuf_modifier(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
    extent: vk::Extent3D,
    display_modifiers: &[u64],
) -> Option<ExampleModifier> {
    if display_modifiers.is_empty() {
        return None;
    }
    let count = {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: `physical_device` belongs to `instance` and the chain is
        // fully initialised.
        unsafe {
            instance.get_physical_device_format_properties2(physical_device, format, &mut props)
        };
        list.drm_format_modifier_count as usize
    };
    if count == 0 {
        return None;
    }
    let mut properties = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut properties);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the slice outlives the call and has `count` entries.
        unsafe {
            instance.get_physical_device_format_properties2(physical_device, format, &mut props)
        };
    }
    for properties in properties {
        if !properties.drm_format_modifier_tiling_features.contains(
            vk::FormatFeatureFlags::COLOR_ATTACHMENT
                | vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND,
        ) || !(1..=4).contains(&properties.drm_format_modifier_plane_count)
        {
            continue;
        }
        if properties.drm_format_modifier == DRM_FORMAT_MOD_LINEAR
            || !display_modifiers.contains(&properties.drm_format_modifier)
        {
            continue;
        }
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(properties.drm_format_modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .push_next(&mut modifier_info)
            .push_next(&mut external);
        let mut external_props = vk::ExternalImageFormatProperties::default();
        let mut out = vk::ImageFormatProperties2::default().push_next(&mut external_props);
        // SAFETY: both chained structures are fully initialised and the
        // physical device belongs to the instance.
        let supported = unsafe {
            instance.get_physical_device_image_format_properties2(physical_device, &info, &mut out)
        }
        .is_ok();
        if supported
            && extent.width <= out.image_format_properties.max_extent.width
            && extent.height <= out.image_format_properties.max_extent.height
            && external_props
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
            && external_props
                .external_memory_properties
                .compatible_handle_types
                .contains(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        {
            return Some(ExampleModifier {
                modifier: properties.drm_format_modifier,
                plane_count: properties.drm_format_modifier_plane_count,
            });
        }
    }
    None
}

/// Creates one tiled DMA-BUF image for `selected` and exports its planes.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn create_modifier_dmabuf_image(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    extent: vk::Extent3D,
    format: vk::Format,
    selected: ExampleModifier,
) -> Result<(vk::Image, vk::DeviceMemory, u64, Vec<DmaBufPlaneData>), RendererError> {
    let modifiers = [selected.modifier];
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut modifier_list =
        vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
    let create_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external)
        .push_next(&mut modifier_list);
    // SAFETY: the create info is fully initialised and both chained structs
    // outlive the call.
    let image = unsafe { device.create_image(&create_info, None) }?;
    let modifier_device = ash::ext::image_drm_format_modifier::Device::new(instance, device);
    let mut actual = vk::ImageDrmFormatModifierPropertiesEXT::default();
    // SAFETY: `image` is live and the extension is enabled on this device.
    if let Err(error) =
        unsafe { modifier_device.get_image_drm_format_modifier_properties(image, &mut actual) }
    {
        // SAFETY: the image owns no memory yet.
        unsafe { device.destroy_image(image, None) };
        return Err(RendererError::from(error));
    }
    if actual.drm_format_modifier != selected.modifier {
        // SAFETY: the image owns no memory yet.
        unsafe { device.destroy_image(image, None) };
        return Err(RendererError(
            "the driver chose a different DRM format modifier".to_owned(),
        ));
    }
    let layout_result = (|| -> Result<Vec<(u32, u32)>, RendererError> {
        let mut layouts = Vec::with_capacity(selected.plane_count as usize);
        for index in 0..selected.plane_count {
            let aspect_mask = match index {
                0 => vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                1 => vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                2 => vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                _ => vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
            };
            let subresource = vk::ImageSubresource {
                aspect_mask,
                mip_level: 0,
                array_layer: 0,
            };
            // SAFETY: `image` is live and `aspect_mask` names a valid plane.
            let plane = unsafe { device.get_image_subresource_layout(image, subresource) };
            let offset = u32::try_from(plane.offset)
                .map_err(|_| RendererError("DMA-BUF plane offset exceeds 32 bits".to_owned()))?;
            let stride = u32::try_from(plane.row_pitch)
                .map_err(|_| RendererError("DMA-BUF row pitch exceeds 32 bits".to_owned()))?;
            if stride == 0 {
                return Err(RendererError(
                    "DMA-BUF modifier plane has a zero stride".to_owned(),
                ));
            }
            layouts.push((offset, stride));
        }
        Ok(layouts)
    })();
    let layouts = match layout_result {
        Ok(layouts) => layouts,
        Err(error) => {
            // SAFETY: the image owns no memory yet.
            unsafe { device.destroy_image(image, None) };
            return Err(error);
        }
    };
    let (image, memory) = allocate_exportable_dmabuf_memory(
        instance,
        physical_device,
        device,
        image,
        &layouts,
        extent.width,
        format,
    )?;
    let planes = match export_dmabuf_planes(instance, device, memory, &layouts) {
        Ok(planes) => planes,
        Err(error) => {
            // SAFETY: both were created here and are not in use.
            unsafe {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            return Err(error);
        }
    };
    Ok((image, memory, actual.drm_format_modifier, planes))
}

/// Allocates dedicated, exportable DMA-BUF memory for `image` and binds it.
#[cfg(target_os = "linux")]
fn allocate_exportable_dmabuf_memory(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    image: vk::Image,
    layouts: &[(u32, u32)],
    width: u32,
    format: vk::Format,
) -> Result<(vk::Image, vk::DeviceMemory), RendererError> {
    // SAFETY: the image was just created by this device.
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let memory_type = match find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )
    .or_else(|_| {
        find_memory_type(
            instance,
            physical_device,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
    }) {
        Ok(memory_type) => memory_type,
        Err(error) => {
            // SAFETY: the image owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(error);
        }
    };
    let bytes_per_texel = match format {
        vk::Format::R16G16B16A16_SFLOAT => 8,
        _ => 4,
    };
    let min_stride = width.saturating_mul(bytes_per_texel);
    if let Some(&(_, stride)) = layouts.first()
        && (stride == 0 || stride < min_stride)
    {
        // SAFETY: the image owns no memory.
        unsafe { device.destroy_image(image, None) };
        return Err(RendererError(format!(
            "the DMA-BUF plane stride {stride} is shorter than {min_stride}"
        )));
    }
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut export = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type)
        .push_next(&mut dedicated)
        .push_next(&mut export);
    // SAFETY: the requirements came from this image, the type from the
    // device, and the allocation is dedicated and exportable.
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: the image owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(RendererError::from(error));
        }
    };
    // SAFETY: the allocation satisfies the image's requirements.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: destroy the image before freeing its memory.
        unsafe {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        return Err(RendererError::from(error));
    }
    Ok((image, memory))
}

/// Exports one DMA-BUF descriptor for `memory` and duplicates it per plane.
#[cfg(target_os = "linux")]
fn export_dmabuf_planes(
    instance: &ash::Instance,
    device: &ash::Device,
    memory: vk::DeviceMemory,
    layouts: &[(u32, u32)],
) -> Result<Vec<DmaBufPlaneData>, RendererError> {
    let external_memory_fd = ash::khr::external_memory_fd::Device::new(instance, device);
    let fd_info = vk::MemoryGetFdInfoKHR::default()
        .memory(memory)
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    // SAFETY: a live, exportable, dedicated allocation this slot owns.
    let raw_fd = match unsafe { external_memory_fd.get_memory_fd(&fd_info) } {
        Ok(fd) if fd >= 0 => fd,
        Ok(_) => {
            return Err(RendererError(
                "vkGetMemoryFdKHR returned an invalid descriptor".to_owned(),
            ));
        }
        Err(error) => return Err(RendererError::from(error)),
    };
    // SAFETY: vkGetMemoryFdKHR returned a new non-negative descriptor owned
    // here on success.
    let base_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut planes = Vec::with_capacity(layouts.len());
    let mut base_fd = Some(base_fd);
    for &(offset, stride) in layouts {
        let fd = match base_fd.take() {
            Some(fd) => fd,
            None => planes
                .first()
                .map(|plane: &DmaBufPlaneData| plane.fd.try_clone())
                .transpose()
                .map_err(|error| {
                    RendererError(format!("cannot duplicate the DMA-BUF descriptor: {error}"))
                })?
                .ok_or_else(|| RendererError("the DMA-BUF plane list is empty".to_owned()))?,
        };
        planes.push(DmaBufPlaneData { fd, offset, stride });
    }
    Ok(planes)
}

/// Creates one extern-memory-tiled image (or linear fallback) whose dedicated
/// memory is exportable as a DMA-BUF descriptor, and returns the image,
/// memory, modifier and exported planes.
#[cfg(target_os = "linux")]
fn create_dmabuf_image(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    extent: vk::Extent3D,
    format: vk::Format,
    image_drm_format_modifier: bool,
    display_modifiers: &[u64],
) -> Result<(vk::Image, vk::DeviceMemory, u64, Vec<DmaBufPlaneData>), RendererError> {
    if image_drm_format_modifier
        && let Some(selected) =
            select_dmabuf_modifier(instance, physical_device, format, extent, display_modifiers)
    {
        match create_modifier_dmabuf_image(
            instance,
            physical_device,
            device,
            extent,
            format,
            selected,
        ) {
            Ok(result) => return Ok(result),
            Err(error) => {
                eprintln!("vulkan-source: modifier DMA-BUF image failed ({error}); using linear");
            }
        }
    }
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let create_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external);
    // SAFETY: the create info is fully initialised and names the DMA-BUF
    // external memory handle type.
    let image = unsafe { device.create_image(&create_info, None) }?;
    let subresource = vk::ImageSubresource {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        array_layer: 0,
    };
    // SAFETY: the image is live, linear and has one color subresource.
    let plane = unsafe { device.get_image_subresource_layout(image, subresource) };
    let (Ok(offset), Ok(stride)) = (u32::try_from(plane.offset), u32::try_from(plane.row_pitch))
    else {
        // SAFETY: the image owns no memory.
        unsafe { device.destroy_image(image, None) };
        return Err(RendererError(
            "the DMA-BUF plane layout exceeds 32 bits".to_owned(),
        ));
    };
    let layouts = [(offset, stride)];
    let (image, memory) = allocate_exportable_dmabuf_memory(
        instance,
        physical_device,
        device,
        image,
        &layouts,
        extent.width,
        format,
    )?;
    let planes = match export_dmabuf_planes(instance, device, memory, &layouts) {
        Ok(planes) => planes,
        Err(error) => {
            // SAFETY: both were created here and are not in use.
            unsafe {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            return Err(error);
        }
    };
    Ok((image, memory, DRM_FORMAT_MOD_LINEAR, planes))
}

/// Builds the DMA-BUF target: a ring of exported images and the shared
/// counter naming the slot confirmed on screen.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn create_dmabuf_target(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    render_pass: vk::RenderPass,
    extent: vk::Extent3D,
    format: vk::Format,
    size: PhysicalSize,
    image_drm_format_modifier: bool,
    modifiers: &[u64],
) -> Result<TargetKind, RendererError> {
    let mut slots = Vec::with_capacity(TARGET_SLOTS);
    for _ in 0..TARGET_SLOTS {
        match DmaBufSlot::new(
            instance,
            physical_device,
            device,
            render_pass,
            extent,
            format,
            size,
            image_drm_format_modifier,
            modifiers,
        ) {
            Ok(slot) => slots.push(slot),
            Err(error) => {
                destroy_dmabuf_slots(device, &slots);
                return Err(error);
            }
        }
    }
    Ok(TargetKind::DmaBuf {
        slots,
        shown: Arc::new(AtomicUsize::new(0)),
        cursor: 0,
    })
}

#[cfg(target_os = "linux")]
fn destroy_dmabuf_slots(device: &ash::Device, slots: &[DmaBufSlot]) {
    // SAFETY: the caller guarantees no submission references them and the
    // device owns every handle.
    unsafe {
        for slot in slots {
            device.destroy_framebuffer(slot.framebuffer, None);
            device.destroy_image_view(slot.image_view, None);
            device.destroy_image(slot.image, None);
            device.free_memory(slot.image_memory, None);
        }
    }
}

#[cfg(target_os = "windows")]
impl SharedSlot {
    /// Creates one shared image and its framebuffer, returning the NT handle
    /// of its memory. A failure frees whatever this slot created.
    fn new(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        render_pass: vk::RenderPass,
        extent: vk::Extent3D,
        format: vk::Format,
        size: PhysicalSize,
    ) -> Result<(Self, vk::HANDLE), RendererError> {
        let (image, image_memory) =
            create_shared_image(instance, physical_device, device, extent, format)?;
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(0)
            .level_count(1)
            .base_array_layer(0)
            .layer_count(1);
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(subresource);
        // SAFETY: the image is live and was created for this view type.
        let image_view = match unsafe { device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                // SAFETY: the image and memory were created here, unused.
                unsafe {
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        let attachments = [image_view];
        let framebuffer_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&attachments)
            .width(size.width)
            .height(size.height)
            .layers(1);
        // SAFETY: the attachment matches the render pass's only attachment.
        let framebuffer = match unsafe { device.create_framebuffer(&framebuffer_info, None) } {
            Ok(framebuffer) => framebuffer,
            Err(error) => {
                // SAFETY: the objects were created here, unused.
                unsafe {
                    device.destroy_image_view(image_view, None);
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        let win32 = ash::khr::external_memory_win32::Device::new(instance, device);
        let handle_info = vk::MemoryGetWin32HandleInfoKHR::default()
            .memory(image_memory)
            .handle_type(D3D12_RESOURCE);
        // SAFETY: a live, exportable, dedicated allocation this slot owns.
        let handle = match unsafe { win32.get_memory_win32_handle(&handle_info) } {
            Ok(handle) => handle,
            Err(error) => {
                // SAFETY: the objects were created here, unused.
                unsafe {
                    device.destroy_framebuffer(framebuffer, None);
                    device.destroy_image_view(image_view, None);
                    device.destroy_image(image, None);
                    device.free_memory(image_memory, None);
                }
                return Err(RendererError::from(error));
            }
        };
        Ok((
            Self {
                image,
                image_memory,
                image_view,
                framebuffer,
                last_value: 0,
            },
            handle,
        ))
    }
}

/// Builds the shared target: the pool, two exported fences and three shared
/// images. A partial failure destroys everything created so far.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn create_shared_target(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    render_pass: vk::RenderPass,
    extent: vk::Extent3D,
    format: vk::Format,
    size: PhysicalSize,
) -> Result<TargetKind, RendererError> {
    let pool = Arc::new(SharedPool::new(
        shared_adapter_luid(instance, physical_device)?,
        size,
    ));
    let produced = create_timeline_semaphore(device)?;
    let consumed = match create_timeline_semaphore(device) {
        Ok(consumed) => consumed,
        Err(error) => {
            // SAFETY: created here and unused.
            unsafe { device.destroy_semaphore(produced, None) };
            return Err(error);
        }
    };
    let mut slots = Vec::with_capacity(TARGET_SLOTS);
    let mut handles = Vec::with_capacity(TARGET_SLOTS);
    for _ in 0..TARGET_SLOTS {
        match SharedSlot::new(
            instance,
            physical_device,
            device,
            render_pass,
            extent,
            format,
            size,
        ) {
            Ok((slot, handle)) => {
                slots.push(slot);
                handles.push(handle);
            }
            Err(error) => {
                // Close the image handles exported so far by handing them to
                // a throwaway record, then tear down the GPU objects.
                close_handles(&handles);
                destroy_shared_slots(device, &slots);
                // SAFETY: created here and unused.
                unsafe {
                    device.destroy_semaphore(produced, None);
                    device.destroy_semaphore(consumed, None);
                }
                return Err(error);
            }
        }
    }
    let produced_handle = match export_semaphore_handle(instance, device, produced) {
        Ok(handle) => handle,
        Err(error) => {
            close_handles(&handles);
            destroy_shared_slots(device, &slots);
            // SAFETY: created here and unused.
            unsafe {
                device.destroy_semaphore(produced, None);
                device.destroy_semaphore(consumed, None);
            }
            return Err(error);
        }
    };
    let consumed_handle = match export_semaphore_handle(instance, device, consumed) {
        Ok(handle) => handle,
        Err(error) => {
            close_handles(&handles);
            close_handles(&[produced_handle]);
            destroy_shared_slots(device, &slots);
            // SAFETY: created here and unused.
            unsafe {
                device.destroy_semaphore(produced, None);
                device.destroy_semaphore(consumed, None);
            }
            return Err(error);
        }
    };
    let mut textures = [std::ptr::null_mut(); TARGET_SLOTS];
    for (index, handle) in handles.iter().enumerate() {
        textures[index] = *handle as *mut c_void;
    }
    *pool.handles.lock().unwrap_or_else(|e| e.into_inner()) = Some(SharedHandles::new(
        textures,
        produced_handle as *mut c_void,
        consumed_handle as *mut c_void,
    ));
    Ok(TargetKind::Shared {
        pool,
        slots,
        produced,
        consumed,
        next_value: 1,
    })
}

/// Closes exported NT handles that no `SharedHandles` record took.
#[cfg(target_os = "windows")]
fn close_handles(handles: &[vk::HANDLE]) {
    let mut textures = [std::ptr::null_mut(); TARGET_SLOTS];
    for (index, handle) in handles.iter().enumerate().take(TARGET_SLOTS) {
        textures[index] = *handle as *mut c_void;
    }
    // The record closes every non-null handle when it drops.
    drop(SharedHandles::new(
        textures,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    ));
}

/// Destroys shared slots' GPU objects; their NT handles belong to the
/// `SharedHandles` record.
#[cfg(target_os = "windows")]
fn destroy_shared_slots(device: &ash::Device, slots: &[SharedSlot]) {
    // SAFETY: the caller guarantees no submission references them.
    unsafe {
        for slot in slots {
            device.destroy_framebuffer(slot.framebuffer, None);
            device.destroy_image_view(slot.image_view, None);
            device.destroy_image(slot.image, None);
            device.free_memory(slot.image_memory, None);
        }
    }
}

/// The offscreen format: RGBA8 when it can be a colour attachment and a
/// transfer source, else BGRA8.
fn graphics_format(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Option<vk::Format> {
    [vk::Format::R8G8B8A8_UNORM, vk::Format::B8G8R8A8_UNORM]
        .into_iter()
        .find(|format| {
            // SAFETY: `physical_device` belongs to `instance`.
            let properties =
                unsafe { instance.get_physical_device_format_properties(physical_device, *format) };
            properties.optimal_tiling_features.contains(
                vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_SRC,
            )
        })
}

/// Releases an exported DMA-BUF image from this device's queue family into
/// the external consumer in `GENERAL` layout, flushing the render writes.
#[cfg(target_os = "linux")]
fn external_queue_family(queue_family_foreign: bool) -> u32 {
    if queue_family_foreign {
        vk::QUEUE_FAMILY_FOREIGN_EXT
    } else {
        vk::QUEUE_FAMILY_EXTERNAL
    }
}

#[cfg(target_os = "linux")]
fn emit_dmabuf_release_barrier(
    device: &ash::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
    queue_family: u32,
    queue_family_foreign: bool,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::empty())
        .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .new_layout(vk::ImageLayout::GENERAL)
        .src_queue_family_index(queue_family)
        .dst_queue_family_index(external_queue_family(queue_family_foreign))
        .image(image)
        .subresource_range(dmabuf_subresource_range());
    // SAFETY: `command` is recording and owns `image`'s previous render
    // pass; the barrier transitions it for the external consumer.
    unsafe {
        device.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            std::slice::from_ref(&barrier),
        );
    }
}

/// Acquires an exported DMA-BUF image back from the external consumer into
/// this device's queue family in `COLOR_ATTACHMENT_OPTIMAL` layout.
#[cfg(target_os = "linux")]
fn emit_dmabuf_acquire_barrier(
    device: &ash::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
    queue_family: u32,
    queue_family_foreign: bool,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .old_layout(vk::ImageLayout::GENERAL)
        .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .src_queue_family_index(external_queue_family(queue_family_foreign))
        .dst_queue_family_index(queue_family)
        .image(image)
        .subresource_range(dmabuf_subresource_range());
    // SAFETY: `command` is recording; the barrier acquires the external
    // image for this queue family before the render pass writes it.
    unsafe {
        device.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            std::slice::from_ref(&barrier),
        );
    }
}

#[cfg(target_os = "linux")]
fn dmabuf_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

/// Whether a delivery mode needs Linux DMA-BUF external memory support.
fn delivery_requires_linux_dmabuf(delivery: Delivery) -> bool {
    #[cfg(target_os = "linux")]
    {
        delivery == Delivery::DmaBuf
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = delivery;
        false
    }
}

/// Whether `physical_device` advertises both Linux DMA-BUF external-memory
/// extensions before any DMA-BUF format query uses them.
#[cfg(target_os = "linux")]
fn has_linux_dmabuf_extensions(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> bool {
    // SAFETY: `physical_device` belongs to `instance`.
    let Ok(available) =
        (unsafe { instance.enumerate_device_extension_properties(physical_device) })
    else {
        return false;
    };
    let has = |name: &std::ffi::CStr| {
        available.iter().any(|extension| {
            extension
                .extension_name_as_c_str()
                .is_ok_and(|advertised| advertised == name)
        })
    };
    has(ash::khr::external_memory_fd::NAME) && has(ash::ext::external_memory_dma_buf::NAME)
}

#[cfg(not(target_os = "linux"))]
fn has_linux_dmabuf_extensions(
    _instance: &ash::Instance,
    _physical_device: vk::PhysicalDevice,
) -> bool {
    false
}

/// The contract frame format for a Vulkan target format.
#[cfg(target_os = "linux")]
fn frame_format_for(format: vk::Format) -> Result<FrameFormat, RendererError> {
    match format {
        vk::Format::R8G8B8A8_UNORM => Ok(FrameFormat::Rgba8),
        vk::Format::B8G8R8A8_UNORM => Ok(FrameFormat::Bgra8),
        other => Err(RendererError(format!(
            "Vulkan format {} has no DMA-BUF frame format",
            other.as_raw()
        ))),
    }
}

/// Creates the instance with the portability enumeration the macOS loader
/// needs. Both the extension and the flag are required together.
fn create_instance(entry: &ash::Entry) -> Result<ash::Instance, RendererError> {
    // SAFETY: enumerating instance extensions needs only a live entry.
    let available = unsafe { entry.enumerate_instance_extension_properties(None) }
        .map_err(RendererError::from)?;
    let portability = available.iter().any(|extension| {
        extension
            .extension_name_as_c_str()
            .is_ok_and(|name| name == ash::khr::portability_enumeration::NAME)
    });

    let mut extensions: Vec<*const std::ffi::c_char> = Vec::new();
    let mut flags = vk::InstanceCreateFlags::empty();
    if portability {
        extensions.push(ash::khr::portability_enumeration::NAME.as_ptr());
        flags |= vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR;
    }

    let application = vk::ApplicationInfo::default()
        .application_name(c"nsh-vulkan-source")
        .application_version(vk::make_api_version(0, 1, 0, 0))
        .engine_name(c"nsh-render")
        .engine_version(vk::make_api_version(0, 1, 0, 0))
        // 1.2 on purpose: MoltenVK reports 1.4 now, but the loader and the
        // device below request only what this demo uses.
        .api_version(vk::make_api_version(0, 1, 2, 0));
    let create_info = vk::InstanceCreateInfo::default()
        .application_info(&application)
        .enabled_extension_names(&extensions)
        .flags(flags);

    // SAFETY: the create info is fully initialised by the builders above and
    // names extensions the loader reported.
    unsafe { entry.create_instance(&create_info, None) }.map_err(RendererError::from)
}

/// The graphics queue family of `physical_device`.
fn graphics_queue_family(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<u32, RendererError> {
    // SAFETY: the physical device was enumerated from this instance.
    unsafe { instance.get_physical_device_queue_family_properties(physical_device) }
        .iter()
        .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        .map(|index| index as u32)
        .ok_or_else(|| RendererError("the device has no graphics queue".to_owned()))
}

/// The device extensions enabled for a logical device, with the Linux
/// optional features reflected for the renderer's hot paths.
struct EnabledExtensions {
    names: Vec<*const std::ffi::c_char>,
    #[cfg(target_os = "linux")]
    sync_fd: bool,
    #[cfg(target_os = "linux")]
    queue_family_foreign: bool,
    #[cfg(target_os = "linux")]
    image_drm_format_modifier: bool,
}

/// The device extensions this renderer enables, from one enumeration of what
/// `physical_device` advertises.
///
/// `VK_KHR_portability_subset` is enabled whenever it is advertised (the
/// spec requires it on portability implementations). `need_apple_metal`
/// requires `VK_EXT_metal_objects`; `need_windows_external` requires the
/// external-memory and external-semaphore extensions. A required extension
/// the device lacks is an error: the source reports it rather than falling
/// back to a CPU readback.
#[allow(clippy::too_many_arguments)]
fn collect_device_extensions(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    need_apple_metal: bool,
    need_windows_external: bool,
    need_linux_external: bool,
) -> Result<EnabledExtensions, RendererError> {
    // SAFETY: `physical_device` came from this instance; the returned
    // extension list belongs to it.
    let available = unsafe { instance.enumerate_device_extension_properties(physical_device) }
        .map_err(RendererError::from)?;
    let has = |name: &std::ffi::CStr| {
        available.iter().any(|extension| {
            extension
                .extension_name_as_c_str()
                .is_ok_and(|advertised| advertised == name)
        })
    };

    let mut enabled: Vec<*const std::ffi::c_char> = Vec::new();
    #[cfg(target_os = "linux")]
    let mut sync_fd = false;
    #[cfg(target_os = "linux")]
    let mut queue_family_foreign = false;
    #[cfg(target_os = "linux")]
    let mut image_drm_format_modifier = false;
    if has(ash::khr::portability_subset::NAME) {
        enabled.push(ash::khr::portability_subset::NAME.as_ptr());
    }
    #[cfg(target_vendor = "apple")]
    if need_apple_metal {
        if !has(ash::ext::metal_objects::NAME) {
            return Err(RendererError(
                "the Vulkan device does not support VK_EXT_metal_objects: an \
                 IOSurface frame cannot be imported, and this source does not fall \
                 back to a CPU readback"
                    .to_owned(),
            ));
        }
        enabled.push(ash::ext::metal_objects::NAME.as_ptr());
    }
    #[cfg(target_os = "windows")]
    if need_windows_external {
        for name in [
            ash::khr::external_memory_win32::NAME,
            ash::khr::external_semaphore_win32::NAME,
        ] {
            if !has(name) {
                return Err(RendererError(format!(
                    "the Vulkan device does not support {}: a shared D3D12 frame \
                     cannot be exported, and this source does not fall back to a CPU \
                     readback",
                    name.to_string_lossy()
                )));
            }
            enabled.push(name.as_ptr());
        }
    }
    #[cfg(target_os = "linux")]
    if need_linux_external {
        for name in [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
        ] {
            if !has(name) {
                return Err(RendererError(format!(
                    "the Vulkan device does not support {}: a DMA-BUF frame cannot be \
                     exported, and this source does not fall back to a CPU readback",
                    name.to_string_lossy()
                )));
            }
            enabled.push(name.as_ptr());
        }
        if has(ash::khr::external_semaphore_fd::NAME) {
            enabled.push(ash::khr::external_semaphore_fd::NAME.as_ptr());
            sync_fd = true;
        }
        if has(ash::ext::queue_family_foreign::NAME) {
            enabled.push(ash::ext::queue_family_foreign::NAME.as_ptr());
            queue_family_foreign = true;
        }
        let modifier = ash::ext::image_drm_format_modifier::NAME;
        if has(modifier) {
            // SAFETY: `physical_device` belongs to `instance`.
            let api_version =
                unsafe { instance.get_physical_device_properties(physical_device) }.api_version;
            let mut dependencies_ok = true;
            let mut dependencies: Vec<&'static std::ffi::CStr> = Vec::new();
            if api_version < vk::API_VERSION_1_2 {
                // Vulkan 1.1 already includes VK_KHR_bind_memory2 and
                // VK_KHR_sampler_ycbcr_conversion; only
                // VK_KHR_image_format_list is not core until 1.2.
                let dependency = ash::khr::image_format_list::NAME;
                if !has(dependency) {
                    dependencies_ok = false;
                } else {
                    dependencies.push(dependency);
                }
            }
            if dependencies_ok {
                for dependency in dependencies {
                    enabled.push(dependency.as_ptr());
                }
                enabled.push(modifier.as_ptr());
                image_drm_format_modifier = true;
            }
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    let _ = need_apple_metal;
    #[cfg(not(target_os = "windows"))]
    let _ = need_windows_external;
    #[cfg(not(target_os = "linux"))]
    let _ = need_linux_external;
    Ok(EnabledExtensions {
        names: enabled,
        #[cfg(target_os = "linux")]
        sync_fd,
        #[cfg(target_os = "linux")]
        queue_family_foreign,
        #[cfg(target_os = "linux")]
        image_drm_format_modifier,
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn create_sync_semaphore(device: &ash::Device) -> Option<vk::Semaphore> {
    let mut export = vk::ExportSemaphoreCreateInfo::default()
        .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let create_info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
    // SAFETY: the create info names a binary semaphore exportable as SYNC_FD.
    match unsafe { device.create_semaphore(&create_info, None) } {
        Ok(semaphore) => Some(semaphore),
        Err(error) => {
            eprintln!("vulkan-source: cannot create a SYNC_FD semaphore: {error}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn export_sync_semaphore_fd(
    instance: &ash::Instance,
    device: &ash::Device,
    semaphore: vk::Semaphore,
) -> Option<OwnedFd> {
    let external = ash::khr::external_semaphore_fd::Device::new(instance, device);
    let info = vk::SemaphoreGetFdInfoKHR::default()
        .semaphore(semaphore)
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    // SAFETY: `semaphore` is live and was created exportable as SYNC_FD.
    match unsafe { external.get_semaphore_fd(&info) } {
        Ok(fd) if fd >= 0 => {
            // SAFETY: vkGetSemaphoreFdKHR returned a new owned descriptor.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        }
        Ok(_) => None,
        Err(error) => {
            eprintln!("vulkan-source: cannot export a SYNC_FD semaphore: {error}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn sync_fd_exportable(instance: &ash::Instance, physical_device: vk::PhysicalDevice) -> bool {
    // SAFETY: `physical_device` belongs to `instance`.
    let api_version =
        unsafe { instance.get_physical_device_properties(physical_device) }.api_version;
    if api_version < vk::API_VERSION_1_1 {
        return false;
    }
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let mut out = vk::ExternalSemaphoreProperties::default();
    // SAFETY: core 1.1 is available on this physical device; both structures
    // are fully initialised.
    unsafe {
        instance.get_physical_device_external_semaphore_properties(
            physical_device,
            &info,
            &mut out,
        );
    }
    out.external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
        && out
            .compatible_handle_types
            .contains(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
}

/// Creates the logical device, optionally enabling the Vulkan 1.2 timeline
/// semaphore a D3D12 fence imports into.
fn create_logical_device(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    queue_family: u32,
    enabled_extensions: &[*const std::ffi::c_char],
    timeline: bool,
) -> Result<ash::Device, RendererError> {
    let priorities = [1.0f32];
    let queue_info = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(queue_family)
        .queue_priorities(&priorities);
    let mut features = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(timeline);
    let mut device_info = vk::DeviceCreateInfo::default()
        .queue_create_infos(std::slice::from_ref(&queue_info))
        .enabled_extension_names(enabled_extensions);
    if timeline {
        device_info = device_info.push_next(&mut features);
    }
    // SAFETY: the create info names one queue family of the physical device,
    // extensions it advertises, and (when requested) a feature the physical
    // device reports.
    unsafe { instance.create_device(physical_device, &device_info, None) }
        .map_err(RendererError::from)
}

/// Creates the command pool one renderer allocates its command buffers from.
fn create_command_pool(
    device: &ash::Device,
    queue_family: u32,
) -> Result<vk::CommandPool, RendererError> {
    let command_pool_info = vk::CommandPoolCreateInfo::default()
        .queue_family_index(queue_family)
        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
    // SAFETY: the pool belongs to a queue family of this device.
    unsafe { device.create_command_pool(&command_pool_info, None) }.map_err(RendererError::from)
}

/// Creates an unsignalled fence owned by `device`.
fn create_fence(device: &ash::Device) -> Result<vk::Fence, RendererError> {
    // SAFETY: the fence belongs to this device and starts unsignalled.
    unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
        .map_err(RendererError::from)
}

/// The Vulkan colour-attachment format a host grant names.
fn vk_format_for(format: FrameFormat) -> Result<vk::Format, RendererError> {
    match format {
        FrameFormat::Bgra8 => Ok(vk::Format::B8G8R8A8_UNORM),
        FrameFormat::Rgba8 => Ok(vk::Format::R8G8B8A8_UNORM),
        FrameFormat::Rgba16Float => Ok(vk::Format::R16G16B16A16_SFLOAT),
        other => Err(RendererError(format!(
            "the host granted {other:?}, which has no Vulkan colour-attachment format"
        ))),
    }
}

/// Whether `physical_device` can use `format` as a colour attachment.
fn supports_color_attachment(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
) -> bool {
    // SAFETY: `physical_device` belongs to `instance`.
    let properties =
        unsafe { instance.get_physical_device_format_properties(physical_device, format) };
    properties
        .optimal_tiling_features
        .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
}

/// Picks the physical device a host-target renderer runs on.
///
/// On Windows a `Some(luid)` pins the selection to the host window's adapter
/// and fails loudly when no device matches: a shared texture cannot cross
/// adapters, and a silent fallback would only produce frames the host cannot
/// open. Format support is verified for the granted format.
fn host_target_physical_device(
    instance: &ash::Instance,
    format: vk::Format,
    adapter_luid: Option<AdapterLuid>,
) -> Result<vk::PhysicalDevice, RendererError> {
    // SAFETY: `instance` is live and owns every physical device listed.
    let devices = unsafe { instance.enumerate_physical_devices() }.map_err(RendererError::from)?;
    #[cfg(target_os = "windows")]
    if let Some(luid) = adapter_luid {
        for &device in &devices {
            if shared_adapter_luid(instance, device).is_ok_and(|device_luid| device_luid == luid) {
                if supports_color_attachment(instance, device, format)
                    && graphics_queue_family(instance, device).is_ok()
                {
                    return Ok(device);
                }
                return Err(RendererError(format!(
                    "the Vulkan device on the host adapter {luid:?} cannot use format {} \
                     as a colour attachment",
                    format.as_raw()
                )));
            }
        }
        return Err(RendererError(format!(
            "no Vulkan device matches the host adapter {luid:?}: a shared texture cannot \
             cross adapters, and this source does not fall back to a CPU readback"
        )));
    }
    #[cfg(not(target_os = "windows"))]
    let _ = adapter_luid;
    for device in devices {
        if !supports_color_attachment(instance, device, format) {
            continue;
        }
        if graphics_queue_family(instance, device).is_err() {
            continue;
        }
        #[cfg(target_os = "linux")]
        {
            if !has_linux_dmabuf_extensions(instance, device) {
                continue;
            }
            // SAFETY: `device` belongs to `instance`.
            let api_version =
                unsafe { instance.get_physical_device_properties(device) }.api_version;
            if api_version < vk::API_VERSION_1_1 {
                continue;
            }
        }
        return Ok(device);
    }
    Err(RendererError(format!(
        "no Vulkan device can use format {} as a colour attachment",
        format.as_raw()
    )))
}

/// Verifies the device can enable a timeline semaphore before one is
/// requested, so a D3D12 fence import is always spec-compliant.
#[cfg(target_os = "windows")]
fn verify_timeline_semaphore(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<(), RendererError> {
    let mut features12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut features2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut features12);
    // SAFETY: the physical device belongs to the instance and the chain is
    // fully initialised.
    unsafe { instance.get_physical_device_features2(physical_device, &mut features2) };
    if features12.timeline_semaphore != vk::TRUE {
        return Err(RendererError(
            "the Vulkan device does not support timeline semaphores: a D3D12 fence cannot \
             be imported, and this source does not fall back to a CPU readback"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Finds a memory type with `required` properties among `type_bits`.
pub(crate) fn find_memory_type(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Result<u32, RendererError> {
    // SAFETY: `physical_device` belongs to `instance`.
    let properties = unsafe { instance.get_physical_device_memory_properties(physical_device) };
    (0..properties.memory_type_count)
        .find(|index| {
            type_bits & (1u32 << index) != 0
                && properties.memory_types[*index as usize]
                    .property_flags
                    .contains(required)
        })
        .ok_or_else(|| RendererError("no Vulkan memory type matches the request".to_owned()))
}

/// Creates a buffer and binds memory with `properties`.
fn create_buffer(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    size: u64,
    usage: vk::BufferUsageFlags,
    properties: vk::MemoryPropertyFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory), RendererError> {
    let create_info = vk::BufferCreateInfo::default()
        .size(size)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: the create info is fully initialised and the size is non-zero.
    let buffer =
        unsafe { device.create_buffer(&create_info, None) }.map_err(RendererError::from)?;
    // SAFETY: the buffer was just created by this device.
    let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
    let memory_type = match find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        properties,
    ) {
        Ok(memory_type) => memory_type,
        Err(error) => {
            // SAFETY: the buffer was created here and owns no memory.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(error);
        }
    };
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: the requirements came from this buffer and the type was
    // picked from the device's own memory types.
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: the buffer was created here and owns no memory.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(RendererError::from(error));
        }
    };
    // SAFETY: the allocation satisfies the buffer's requirements.
    if let Err(error) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
        // SAFETY: both objects were created here and are not in use.
        unsafe {
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
        }
        return Err(RendererError::from(error));
    }
    Ok((buffer, memory))
}

/// Creates an DEVICE_LOCAL image and binds its memory.
fn create_image(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
    extent: vk::Extent3D,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
) -> Result<(vk::Image, vk::DeviceMemory), RendererError> {
    let create_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: the create info is fully initialised and the extent is
    // non-zero (the caller rejects zero-sized targets).
    let image = unsafe { device.create_image(&create_info, None) }.map_err(RendererError::from)?;
    // SAFETY: the image was just created by this device.
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let memory_type = match find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    ) {
        Ok(memory_type) => memory_type,
        Err(error) => {
            // SAFETY: the image was created here and owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(error);
        }
    };
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: the requirements came from this image and the type was picked
    // from the device's own memory types.
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: the image was created here and owns no memory.
            unsafe { device.destroy_image(image, None) };
            return Err(RendererError::from(error));
        }
    };
    // SAFETY: the allocation satisfies the image's requirements.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: destroy the image before freeing the memory it uses.
        unsafe {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        return Err(RendererError::from(error));
    }
    Ok((image, memory))
}

/// Uploads the triangle's vertices to a host-visible buffer.
fn upload_vertices(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: &ash::Device,
) -> Result<(vk::Buffer, vk::DeviceMemory), RendererError> {
    let bytes = std::mem::size_of_val(&TRIANGLE) as u64;
    let (buffer, memory) = create_buffer(
        instance,
        physical_device,
        device,
        bytes,
        vk::BufferUsageFlags::VERTEX_BUFFER,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )?;
    // SAFETY: the buffer is host-visible and exactly `bytes` long;
    // `TRIANGLE` is `repr(C)` and fully initialised, so its bytes are valid
    // vertex data. The mapping is unmapped before the buffer is used.
    let pointer = match unsafe { device.map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty()) }
    {
        Ok(pointer) => pointer,
        Err(error) => {
            // SAFETY: both objects were created here and are unused.
            unsafe {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
            }
            return Err(RendererError::from(error));
        }
    };
    // SAFETY: `pointer` is the live mapping of `bytes` bytes just returned
    // by `vkMapMemory`; the source range is the initialised vertex array.
    unsafe {
        std::ptr::copy_nonoverlapping(
            TRIANGLE.as_ptr().cast::<u8>(),
            pointer.cast::<u8>(),
            bytes as usize,
        );
        device.unmap_memory(memory);
    }
    Ok((buffer, memory))
}

/// The single-attachment render pass: clear, draw, and leave the image in
/// `final_layout` — `TRANSFER_SRC_OPTIMAL` for a readback target and
/// `COLOR_ATTACHMENT_OPTIMAL` for a presented surface or exported DMA-BUF.
fn create_render_pass(
    device: &ash::Device,
    format: vk::Format,
    final_layout: vk::ImageLayout,
) -> Result<vk::RenderPass, RendererError> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(final_layout);
    let color_attachment = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_attachments = [color_attachment];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_attachments);
    let attachments = [attachment];
    let subpasses = [subpass];
    let mut dependencies = vec![
        vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
    ];
    if final_layout == vk::ImageLayout::TRANSFER_SRC_OPTIMAL {
        dependencies.push(
            vk::SubpassDependency::default()
                .src_subpass(0)
                .dst_subpass(vk::SUBPASS_EXTERNAL)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
        );
    }
    let create_info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    // SAFETY: every referenced array outlives this call and describes one
    // colour attachment and one subpass.
    unsafe { device.create_render_pass(&create_info, None) }.map_err(RendererError::from)
}

/// The pipeline layout: one four-byte push constant, no descriptor sets.
fn create_pipeline_layout(device: &ash::Device) -> Result<vk::PipelineLayout, RendererError> {
    let push_constant = vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX)
        .offset(0)
        .size(std::mem::size_of::<f32>() as u32);
    let create_info = vk::PipelineLayoutCreateInfo::default()
        .push_constant_ranges(std::slice::from_ref(&push_constant));
    // SAFETY: the create info references a range that outlives this call.
    unsafe { device.create_pipeline_layout(&create_info, None) }.map_err(RendererError::from)
}

/// Builds the graphics pipeline for the triangle.
fn create_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    layout: vk::PipelineLayout,
) -> Result<vk::Pipeline, RendererError> {
    // Each buffer is a complete SPIR-V module produced by the shader
    // compiler; `read_spv` copies it into the words Vulkan wants.
    let vertex_words = ash::util::read_spv(&mut std::io::Cursor::new(VERTEX_SPIRV))
        .map_err(|error| RendererError(format!("vertex SPIR-V is invalid: {error}")))?;
    let fragment_words = ash::util::read_spv(&mut std::io::Cursor::new(FRAGMENT_SPIRV))
        .map_err(|error| RendererError(format!("fragment SPIR-V is invalid: {error}")))?;

    let vertex_info = vk::ShaderModuleCreateInfo::default().code(&vertex_words);
    let fragment_info = vk::ShaderModuleCreateInfo::default().code(&fragment_words);
    // SAFETY: the code arrays outlive the calls and are valid SPIR-V.
    let (vertex_module, fragment_module) = unsafe {
        (
            device.create_shader_module(&vertex_info, None)?,
            device.create_shader_module(&fragment_info, None)?,
        )
    };

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vertex_module)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fragment_module)
            .name(c"main"),
    ];
    let binding = vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(std::mem::size_of::<Vertex>() as u32)
        .input_rate(vk::VertexInputRate::VERTEX);
    let attributes = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32B32_SFLOAT)
            .offset(std::mem::offset_of!(Vertex, color) as u32),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(std::slice::from_ref(&binding))
        .vertex_attribute_descriptions(&attributes);
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    // The viewport and scissor are dynamic so a resize does not rebuild the
    // pipeline.
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic_state =
        vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_attachment = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(false)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
        .attachments(std::slice::from_ref(&blend_attachment));

    let create_info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .color_blend_state(&color_blend)
        .dynamic_state(&dynamic_state)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0);

    // SAFETY: every array the create info references is still alive, and
    // the pipeline is built against this device's render pass.
    let pipelines = unsafe {
        device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            std::slice::from_ref(&create_info),
            None,
        )
    };
    // SAFETY: the modules are no longer needed once the pipeline exists; the
    // pipeline keeps its own compiled copy.
    unsafe {
        device.destroy_shader_module(vertex_module, None);
        device.destroy_shader_module(fragment_module, None);
    }
    pipelines
        .map_err(|(_, result)| RendererError::from(result))
        .map(|pipelines| pipelines[0])
}

/// Destroys a target; every submit that used it was waited on.
/// # Safety
///
/// `device` must own every handle in `target`, `command_pool` must be the
/// pool its command buffer came from, the queue must be idle, and the target
/// must not be used afterwards.
unsafe fn destroy_target(device: &ash::Device, command_pool: vk::CommandPool, target: &Target) {
    // SAFETY: the caller's contract covers every call here: the device owns
    // the handles, the pool owns the command buffer, and nothing is in use.
    unsafe {
        match &target.kind {
            TargetKind::Readback {
                image,
                image_memory,
                image_view,
                framebuffer,
                readback,
                readback_memory,
            } => {
                device.destroy_framebuffer(*framebuffer, None);
                device.destroy_image_view(*image_view, None);
                device.destroy_image(*image, None);
                device.free_memory(*image_memory, None);
                device.destroy_buffer(*readback, None);
                device.free_memory(*readback_memory, None);
            }
            #[cfg(target_vendor = "apple")]
            TargetKind::Surface { slots } => {
                for slot in slots {
                    device.destroy_framebuffer(slot.framebuffer, None);
                    device.destroy_image_view(slot.image_view, None);
                    device.destroy_image(slot.image, None);
                    device.free_memory(slot.image_memory, None);
                    // The IOSurface is released with the `CFRetained` when
                    // the slot drops.
                }
            }
            #[cfg(target_os = "windows")]
            TargetKind::Shared {
                slots,
                produced,
                consumed,
                ..
            } => {
                destroy_shared_slots(device, slots);
                device.destroy_semaphore(*produced, None);
                device.destroy_semaphore(*consumed, None);
            }
            #[cfg(target_os = "linux")]
            TargetKind::DmaBuf { slots, .. } => destroy_dmabuf_slots(device, slots),
        }
        device.free_command_buffers(command_pool, &[target.command]);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_slots_protect_the_shown_slot_across_wraparound() {
        let mut shown = 0_usize;
        let mut cursor = 0_usize;
        let mut sequence = Vec::new();
        for _ in 0..8 {
            let index = select_dmabuf_slot(4, cursor, shown, |_| false).expect("a free slot");
            assert_ne!(shown, index + 1, "the shown slot is never overwritten");
            sequence.push(index);
            shown = index + 1;
            cursor = (index + 1) % 4;
        }
        // Slots 0..3 fill once, then slot 0 is reusable after the wrap while
        // the confirmed slot stays protected.
        assert_eq!(sequence, vec![0, 1, 2, 3, 0, 1, 2, 3]);
        // A held slot is skipped as well.
        assert_eq!(select_dmabuf_slot(4, 0, 0, |index| index == 0), Some(1));
        assert_eq!(select_dmabuf_slot(4, 2, 0, |_| false), Some(2));
        assert_eq!(select_dmabuf_slot(1, 0, 1, |_| false), None);
        assert_eq!(select_dmabuf_slot(0, 0, 0, |_| false), None);
    }

    #[test]
    fn a_dropped_dmabuf_handoff_releases_its_slot() {
        use std::os::fd::AsFd;
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let fd = stream.as_fd().try_clone_to_owned().expect("duplicate fd");
        let frame = DmaBufFrame::new(
            PhysicalSize::new(1, 1),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            DRM_FORMAT_MOD_LINEAR,
            vec![DmaBufPlane::new(fd, 0, 4)],
        )
        .expect("a valid frame");
        let held = Arc::new(AtomicBool::new(true));
        let handoff = DmaBufHandoff {
            frame: Frame::DmaBuf(frame),
            slot: 0,
            held: DmaBufHold(Some(held.clone())),
            shown: Arc::new(AtomicUsize::new(0)),
        };
        drop(handoff);
        assert!(!held.load(Ordering::Acquire));

        let held = Arc::new(AtomicBool::new(true));
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let fd = stream.as_fd().try_clone_to_owned().expect("duplicate fd");
        let frame = DmaBufFrame::new(
            PhysicalSize::new(1, 1),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            DRM_FORMAT_MOD_LINEAR,
            vec![DmaBufPlane::new(fd, 0, 4)],
        )
        .expect("a valid frame");
        let handoff = DmaBufHandoff {
            frame: Frame::DmaBuf(frame),
            slot: 2,
            held: DmaBufHold(Some(held.clone())),
            shown: Arc::new(AtomicUsize::new(0)),
        };
        let (_frame, release, presented) = handoff.into_hooks();
        presented();
        assert!(held.load(Ordering::Acquire));
        release();
        assert!(!held.load(Ordering::Acquire));
    }
}
