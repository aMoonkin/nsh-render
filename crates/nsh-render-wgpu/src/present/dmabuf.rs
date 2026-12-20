//! Vulkan-exported DMA-BUF target slots for the Linux GTK presenter.
//!
//! wgpu cannot create an externally backed texture through its safe API, so
//! the exported image is created on the raw Vulkan device behind wgpu: a
//! linear-tiling `VkImage` with external memory, a dedicated allocation that
//! can be exported through `VK_KHR_external_memory_fd`, and the file
//! descriptor returned by `vkGetMemoryFdKHR` with the DMA-BUF handle type.
//! The image and memory are wrapped back into a `wgpu::Texture` with
//! `wgpu-hal`'s raw-texture hand-off, so wgpu-hal owns their destruction like
//! any other texture.
//!
//! When the device enables `VK_EXT_image_drm_format_modifier` and the
//! display advertises a driver-supported tiled modifier, the exported slots
//! use that modifier; otherwise the layout is DRM `LINEAR` (`modifier` 0).
//! GTK's `GdkDmabufTexture` imports either layout on Wayland/X11 compositors
//! that advertise it. When the Vulkan device lacks the external-memory
//! extensions or the format has no DMA-BUF layout, the caller falls back to
//! the portable CPU-readback pool.

use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use ash::vk;
use nsh_render_core::{
    AlphaMode, ColorSpace, DmaBufFrame, DmaBufPlane, FrameFormat, PhysicalSize, RenderError,
    protocol::codes,
};

use super::{TargetBacking, TargetSlot};

/// The DRM format modifier for row-major (linear) memory.
pub(crate) const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// One exported DMA-BUF plane: its descriptor and byte layout.
pub(crate) struct DmaBufExportPlane {
    /// The exported plane descriptor, kept open for the slot's lifetime.
    pub(crate) fd: OwnedFd,
    /// The byte offset of the plane's first row.
    pub(crate) offset: u32,
    /// The byte stride between rows.
    pub(crate) stride: u32,
}

/// One slot's exported DMA-BUF and the layout the presenter hands to GTK.
pub(crate) struct DmaBufExport {
    /// The frame format the Vulkan image was created with.
    pub(crate) format: FrameFormat,
    /// The DRM format modifier of the exported memory.
    pub(crate) modifier: u64,
    /// One to four exported planes, all backed by the slot's single
    /// allocation (non-disjoint).
    pub(crate) planes: Vec<DmaBufExportPlane>,
}

impl DmaBufExport {
    /// Duplicates the exported descriptors into one frame's planes and
    /// builds the validated contract frame.
    pub(crate) fn frame(
        &self,
        size: PhysicalSize,
        color_space: ColorSpace,
        alpha: AlphaMode,
    ) -> Result<DmaBufFrame, RenderError> {
        let mut planes = Vec::with_capacity(self.planes.len());
        for plane in &self.planes {
            let fd = plane.fd.try_clone().map_err(|error| {
                RenderError::new(
                    codes::DEVICE_LOST,
                    format!("cannot duplicate the DMA-BUF descriptor: {error}"),
                )
            })?;
            planes.push(DmaBufPlane::new(fd, plane.offset, plane.stride));
        }
        DmaBufFrame::new(size, self.format, color_space, alpha, self.modifier, planes)
    }
}

/// Keeps exported Vulkan semaphores alive until their GPU submission
/// completes, destroying them only after the work is done.
pub(crate) struct SemaphoreReaper {
    device: ash::Device,
    semaphores: Mutex<Vec<(u64, vk::Semaphore)>>,
    next_id: AtomicU64,
    /// Retains the wgpu device whose raw `VkDevice` the semaphores belong to,
    /// so this reaper's `Drop` can never touch a destroyed `VkDevice`.
    _device: Arc<wgpu::Device>,
}

// SAFETY: `ash::Device` is a thread-safe dispatch table and logical-device
// handle; the reaper serialises access to its semaphore list with a mutex.
unsafe impl Send for SemaphoreReaper {}
// SAFETY: as above.
unsafe impl Sync for SemaphoreReaper {}

impl SemaphoreReaper {
    fn new(hal: &wgpu::hal::vulkan::Device, device: &Arc<wgpu::Device>) -> Self {
        Self {
            device: hal.raw_device().clone(),
            semaphores: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            _device: Arc::clone(device),
        }
    }

    /// Stores `semaphore` until [`Self::release`] or [`Self::destroy_all`].
    pub(crate) fn hold(&self, semaphore: vk::Semaphore) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.semaphores
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((id, semaphore));
        id
    }

    /// Destroys the semaphore held under `id`, once its submission is done.
    pub(crate) fn release(&self, id: u64) {
        let semaphore = {
            let mut guard = self
                .semaphores
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            guard
                .iter()
                .position(|(held, _)| *held == id)
                .map(|index| guard.swap_remove(index).1)
        };
        if let Some(semaphore) = semaphore {
            // SAFETY: the caller releases only after the submission that
            // signalled this semaphore has completed; this reaper owns it.
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
    }

    /// Whether any semaphore is still held.
    pub(crate) fn has_pending(&self) -> bool {
        !self
            .semaphores
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    }

    /// Destroys every held semaphore. The caller must ensure the device is
    /// idle (or lost) first.
    pub(crate) fn destroy_all(&self) {
        let pending: Vec<vk::Semaphore> = self
            .semaphores
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .drain(..)
            .map(|(_, semaphore)| semaphore)
            .collect();
        for semaphore in pending {
            // SAFETY: the caller waited for the device to go idle (or knows
            // its generation is being dropped); this reaper owns it.
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
    }
}

impl Drop for SemaphoreReaper {
    fn drop(&mut self) {
        self.destroy_all();
    }
}

/// Creates the semaphore reaper when this device can export external sync
/// file descriptors, or `None` when `VK_KHR_external_semaphore_fd` is
/// unavailable or `SYNC_FD` is not exportable.
pub(crate) fn sync_fd_reaper(device: &Arc<wgpu::Device>) -> Option<Arc<SemaphoreReaper>> {
    // SAFETY: this only checks the device's actual backend.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }?;
    if !hal
        .enabled_device_extensions()
        .contains(&ash::khr::external_semaphore_fd::NAME)
    {
        return None;
    }
    let instance = hal.shared_instance().raw_instance();
    if hal.shared_instance().instance_api_version() < vk::API_VERSION_1_1 {
        return None;
    }
    let physical_device = hal.raw_physical_device();
    // SAFETY: the physical device belongs to the instance it came from.
    let properties = unsafe { instance.get_physical_device_properties(physical_device) };
    if properties.api_version < vk::API_VERSION_1_1 {
        return None;
    }
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let mut out = vk::ExternalSemaphoreProperties::default();
    // SAFETY: core 1.1 is available on both instance and physical device;
    // both structures are fully initialised.
    unsafe {
        instance.get_physical_device_external_semaphore_properties(
            physical_device,
            &info,
            &mut out,
        );
    }
    if !out
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
        || !out
            .compatible_handle_types
            .contains(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
    {
        log::debug!(
            "nsh-render-wgpu: Vulkan external semaphores cannot export SYNC_FD; \
             explicit sync is unavailable"
        );
        return None;
    }
    Some(Arc::new(SemaphoreReaper::new(&hal, device)))
}

/// Creates a binary semaphore exportable as a `SYNC_FD`.
pub(crate) fn create_export_semaphore(device: &wgpu::Device) -> Option<vk::Semaphore> {
    // SAFETY: this only checks the device's actual backend.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }?;
    let mut export = vk::ExportSemaphoreCreateInfo::default()
        .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
    // SAFETY: the create info names a binary semaphore with SYNC_FD export,
    // which the caller verified is supported for this device.
    match unsafe { hal.raw_device().create_semaphore(&info, None) } {
        Ok(semaphore) => Some(semaphore),
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot create an exportable semaphore: {error}");
            None
        }
    }
}

/// The outcome of exporting a signalled semaphore as a `SYNC_FD`.
pub(crate) enum SyncFdExport {
    /// A new owned sync file descriptor.
    Fd(OwnedFd),
    /// The semaphore was already signalled: `vkGetSemaphoreFdKHR` returned
    /// `VK_SUCCESS` with `fd == -1` (valid per `VK_KHR_external_semaphore_fd`).
    AlreadySignaled,
    /// The export failed; the caller falls back to completion-based sync.
    Failed,
}

/// Exports a signalled semaphore as a `SYNC_FD`.
pub(crate) fn export_sync_fd(device: &wgpu::Device, semaphore: vk::Semaphore) -> SyncFdExport {
    // SAFETY: this only checks the device's actual backend.
    let Some(hal) = (unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }) else {
        return SyncFdExport::Failed;
    };
    let instance = hal.shared_instance().raw_instance();
    let raw_device = hal.raw_device();
    let external = ash::khr::external_semaphore_fd::Device::new(instance, raw_device);
    let info = vk::SemaphoreGetFdInfoKHR::default()
        .semaphore(semaphore)
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    // SAFETY: `semaphore` is live and exportable as SYNC_FD on this device.
    match unsafe { external.get_semaphore_fd(&info) } {
        Ok(fd) if fd >= 0 => {
            // SAFETY: vkGetSemaphoreFdKHR returned a new owned descriptor.
            SyncFdExport::Fd(unsafe { OwnedFd::from_raw_fd(fd) })
        }
        Ok(-1) => SyncFdExport::AlreadySignaled,
        Ok(_) => {
            log::debug!("nsh-render-wgpu: vkGetSemaphoreFdKHR returned an invalid descriptor");
            SyncFdExport::Failed
        }
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot export a sync file descriptor: {error}");
            SyncFdExport::Failed
        }
    }
}

/// Whether the queue is a Vulkan queue that can accept an explicit signal
/// semaphore.
pub(crate) fn add_queue_signal_semaphore(queue: &wgpu::Queue, semaphore: vk::Semaphore) -> bool {
    // SAFETY: this only checks the queue's actual backend and enqueues a
    // signal for the next submission on it.
    let Some(hal) = (unsafe { queue.as_hal::<wgpu::hal::api::Vulkan>() }) else {
        return false;
    };
    hal.add_signal_semaphore(semaphore, None);
    true
}

/// The Vulkan image format and contract format of one granted wgpu format.
struct Layout {
    wgpu: wgpu::TextureFormat,
    vk: vk::Format,
    frame: FrameFormat,
}

fn layout(format: wgpu::TextureFormat) -> Option<Layout> {
    match format {
        wgpu::TextureFormat::Rgba8Unorm => Some(Layout {
            wgpu: format,
            vk: vk::Format::R8G8B8A8_UNORM,
            frame: FrameFormat::Rgba8,
        }),
        wgpu::TextureFormat::Bgra8Unorm => Some(Layout {
            wgpu: format,
            vk: vk::Format::B8G8R8A8_UNORM,
            frame: FrameFormat::Bgra8,
        }),
        _ => None,
    }
}

/// The raw Vulkan handles and extension entry points used to export images.
struct Raw<'a> {
    hal: &'a wgpu::hal::vulkan::Device,
    instance: &'a ash::Instance,
    device: &'a ash::Device,
    physical_device: vk::PhysicalDevice,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    external_memory_fd: ash::khr::external_memory_fd::Device,
}

impl<'a> Raw<'a> {
    fn new(hal: &'a wgpu::hal::vulkan::Device) -> Self {
        let device = hal.raw_device();
        let instance = hal.shared_instance().raw_instance();
        let physical_device = hal.raw_physical_device();
        // SAFETY: the physical device belongs to the instance it came from.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let external_memory_fd = ash::khr::external_memory_fd::Device::new(instance, device);
        Self {
            hal,
            instance,
            device,
            physical_device,
            memory_properties,
            external_memory_fd,
        }
    }
}

/// Whether `layout` can be created at `size` as a linear image exportable
/// through a DMA-BUF descriptor on this physical device.
fn external_format_supported(raw: &Raw<'_>, layout: &Layout, size: PhysicalSize) -> bool {
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(layout.vk)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .push_next(&mut external);
    let mut properties = vk::ExternalImageFormatProperties::default();
    let mut out = vk::ImageFormatProperties2::default().push_next(&mut properties);
    // SAFETY: `info` describes the image and `out` chains the external
    // format properties on this instance's physical device.
    let supported = unsafe {
        raw.instance.get_physical_device_image_format_properties2(
            raw.physical_device,
            &info,
            &mut out,
        )
    }
    .is_ok();
    // SAFETY: `raw.physical_device` belongs to `raw.instance`.
    let format_properties = unsafe {
        raw.instance
            .get_physical_device_format_properties(raw.physical_device, layout.vk)
    };
    let linear = format_properties.linear_tiling_features;
    supported
        && size.width <= out.image_format_properties.max_extent.width
        && size.height <= out.image_format_properties.max_extent.height
        && linear.contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
        && linear.contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND)
        && properties
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        && properties
            .external_memory_properties
            .compatible_handle_types
            .contains(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
}

fn dma_buf_enabled(hal: &wgpu::hal::vulkan::Device) -> bool {
    let extensions = hal.enabled_device_extensions();
    let enabled = |name| extensions.contains(&name);
    enabled(ash::khr::external_memory_fd::NAME) && enabled(ash::ext::external_memory_dma_buf::NAME)
}

/// Whether this device can use the DMA-BUF external-memory entry points:
/// both extensions are enabled and Vulkan 1.1 is effective on the instance
/// and the physical device.
pub(crate) fn dma_buf_supported(hal: &wgpu::hal::vulkan::Device) -> bool {
    if !dma_buf_enabled(hal) {
        return false;
    }
    if hal.shared_instance().instance_api_version() < vk::API_VERSION_1_1 {
        return false;
    }
    let instance = hal.shared_instance().raw_instance();
    // SAFETY: the physical device belongs to this instance.
    let properties = unsafe { instance.get_physical_device_properties(hal.raw_physical_device()) };
    properties.api_version >= vk::API_VERSION_1_1
}

/// Whether `(vk_format, modifier, plane_count)` at `extent` can be imported
/// from a DMA-BUF descriptor on this physical device.
pub(crate) fn import_format_supported(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    vk_format: vk::Format,
    modifier: u64,
    plane_count: usize,
    extent: vk::Extent3D,
    modifier_enabled: bool,
) -> bool {
    if !(1..=4).contains(&plane_count) {
        return false;
    }
    if modifier_enabled {
        if !driver_modifier_matches(instance, physical_device, vk_format, modifier, plane_count) {
            return false;
        }
    } else {
        if modifier != DRM_FORMAT_MOD_LINEAR || plane_count != 1 {
            return false;
        }
        let mut properties = vk::FormatProperties2::default();
        // SAFETY: the physical device belongs to the instance and the
        // output structure is fully initialised.
        unsafe {
            instance.get_physical_device_format_properties2(
                physical_device,
                vk_format,
                &mut properties,
            );
        }
        if !properties
            .format_properties
            .linear_tiling_features
            .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
        {
            return false;
        }
    }
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(vk_format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(if modifier_enabled {
            vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
        } else {
            vk::ImageTiling::LINEAR
        })
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .push_next(&mut external);
    if modifier_enabled {
        info = info.push_next(&mut modifier_info);
    }
    let mut properties = vk::ExternalImageFormatProperties::default();
    let mut out = vk::ImageFormatProperties2::default().push_next(&mut properties);
    let supported = unsafe {
        instance.get_physical_device_image_format_properties2(physical_device, &info, &mut out)
    }
    .is_ok();
    supported
        && extent.width <= out.image_format_properties.max_extent.width
        && extent.height <= out.image_format_properties.max_extent.height
        && properties
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        && properties
            .external_memory_properties
            .compatible_handle_types
            .contains(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
}

/// Whether the physical device advertises `modifier` for `vk_format` with
/// `plane_count` planes and colour-attachment tiling features.
fn driver_modifier_matches(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    vk_format: vk::Format,
    modifier: u64,
    plane_count: usize,
) -> bool {
    let count = {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the physical device belongs to the instance and the chain
        // is fully initialised.
        unsafe {
            instance.get_physical_device_format_properties2(
                physical_device,
                vk_format,
                &mut properties,
            );
        }
        list.drm_format_modifier_count as usize
    };
    if count == 0 {
        return false;
    }
    let mut properties = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let reported = {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut properties);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the property array outlives the call and has `count`
        // entries; the physical device belongs to the instance.
        unsafe {
            instance.get_physical_device_format_properties2(physical_device, vk_format, &mut props);
        }
        list.drm_format_modifier_count as usize
    };
    properties.truncate(reported.min(properties.len()));
    let Ok(wanted_planes) = u32::try_from(plane_count) else {
        return false;
    };
    properties.iter().any(|entry| {
        entry.drm_format_modifier == modifier
            && entry.drm_format_modifier_plane_count == wanted_planes
            && entry
                .drm_format_modifier_tiling_features
                .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
    })
}

/// One selected DRM format modifier and its plane count.
#[derive(Clone, Copy)]
struct SelectedModifier {
    modifier: u64,
    plane_count: u32,
}

/// One plane's byte layout queried from the Vulkan image.
struct PlaneLayout {
    offset: u32,
    stride: u32,
}

/// A created exportable image and its queried plane layouts.
struct CreatedImage {
    image: vk::Image,
    modifier: u64,
    planes: Vec<PlaneLayout>,
}

/// Queries the DRM format modifiers the physical device reports for
/// `layout`.
fn driver_modifiers(raw: &Raw<'_>, layout: &Layout) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    let count = {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the physical device belongs to the instance and the chain
        // is fully initialised.
        unsafe {
            raw.instance.get_physical_device_format_properties2(
                raw.physical_device,
                layout.vk,
                &mut props,
            );
        }
        list.drm_format_modifier_count as usize
    };
    if count == 0 {
        return Vec::new();
    }
    let mut properties = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let reported = {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut properties);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the property array outlives the call and has `count`
        // entries; the physical device belongs to the instance.
        unsafe {
            raw.instance.get_physical_device_format_properties2(
                raw.physical_device,
                layout.vk,
                &mut props,
            );
        }
        list.drm_format_modifier_count as usize
    };
    properties.truncate(reported.min(properties.len()));
    properties
}

/// Whether `modifier` can be created at `size` and exported through a
/// DMA-BUF descriptor.
fn modifier_exportable(raw: &Raw<'_>, layout: &Layout, size: PhysicalSize, modifier: u64) -> bool {
    let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(layout.vk)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .push_next(&mut modifier_info)
        .push_next(&mut external);
    let mut properties = vk::ExternalImageFormatProperties::default();
    let mut out = vk::ImageFormatProperties2::default().push_next(&mut properties);
    // SAFETY: `info` describes the modifier image and `out` chains the
    // external format properties on this instance's physical device.
    let supported = unsafe {
        raw.instance.get_physical_device_image_format_properties2(
            raw.physical_device,
            &info,
            &mut out,
        )
    }
    .is_ok();
    supported
        && size.width <= out.image_format_properties.max_extent.width
        && size.height <= out.image_format_properties.max_extent.height
        && properties
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        && properties
            .external_memory_properties
            .compatible_handle_types
            .contains(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
}

/// Chooses a non-linear modifier from the driver's supported modifiers that
/// is also in the display's advertised list, in the display's preference
/// order. No display modifiers or no non-linear intersection returns `None`
/// so the caller falls back to linear.
fn select_modifier(supported: &[(u64, u32)], display: &[u64]) -> Option<SelectedModifier> {
    if display.is_empty() {
        return None;
    }
    for &modifier in display {
        if modifier == DRM_FORMAT_MOD_LINEAR {
            continue;
        }
        if let Some(&(_, plane_count)) = supported
            .iter()
            .find(|(candidate, _)| *candidate == modifier)
            && (1..=4).contains(&plane_count)
        {
            return Some(SelectedModifier {
                modifier,
                plane_count,
            });
        }
    }
    None
}

/// Queries the driver's exportable modifiers and intersects them with the
/// display's advertised modifiers.
fn query_modifier(
    raw: &Raw<'_>,
    layout: &Layout,
    size: PhysicalSize,
    display_modifiers: &[u64],
) -> Option<SelectedModifier> {
    let driver = driver_modifiers(raw, layout);
    let mut supported = Vec::new();
    for properties in driver {
        let features = properties.drm_format_modifier_tiling_features;
        if !features.contains(
            vk::FormatFeatureFlags::COLOR_ATTACHMENT
                | vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND,
        ) {
            continue;
        }
        if !(1..=4).contains(&properties.drm_format_modifier_plane_count) {
            continue;
        }
        if modifier_exportable(raw, layout, size, properties.drm_format_modifier) {
            supported.push((
                properties.drm_format_modifier,
                properties.drm_format_modifier_plane_count,
            ));
        }
    }
    select_modifier(&supported, display_modifiers)
}

/// Builds `slots` Vulkan-backed DMA-BUF targets, or `None` when the device
/// cannot export them (not Vulkan, external-memory extensions missing, or a
/// slot allocation/export failed). The caller falls back to CPU readback.
pub(super) fn slots(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
    slots: usize,
    display_modifiers: &[u64],
) -> Option<Vec<TargetSlot>> {
    if size.is_empty() {
        return None;
    }
    let layout = layout(format)?;
    // SAFETY: this only checks the device's actual backend.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }?;
    if !dma_buf_supported(&hal) {
        log::debug!(
            "nsh-render-wgpu: Vulkan device cannot use DMA-BUF external memory; \
             using CPU readback"
        );
        return None;
    }
    let raw = Raw::new(&hal);
    let modifiers_enabled = hal
        .enabled_device_extensions()
        .contains(&ash::ext::image_drm_format_modifier::NAME);
    if modifiers_enabled
        && let Some(selected) = query_modifier(&raw, &layout, size, display_modifiers)
    {
        let built: Option<Vec<TargetSlot>> = (0..slots)
            .map(|_| slot(device, &raw, size, &layout, Some(selected)))
            .collect();
        if let Some(slots) = built {
            log::info!(
                "render target presentation: Vulkan DMA-BUF (modifier {:#x}, {:?})",
                selected.modifier,
                format
            );
            return Some(slots);
        }
        log::debug!(
            "nsh-render-wgpu: modifier {:#x} slot creation failed; falling back to linear",
            selected.modifier
        );
    }
    if !external_format_supported(&raw, &layout, size) {
        log::debug!(
            "nsh-render-wgpu: DMA-BUF export is not supported for {:?}; using CPU readback",
            format
        );
        return None;
    }
    let slots: Vec<TargetSlot> = (0..slots)
        .map(|_| slot(device, &raw, size, &layout, None))
        .collect::<Option<_>>()?;
    log::info!(
        "render target presentation: Vulkan DMA-BUF (Linear, {:?})",
        format
    );
    Some(slots)
}

fn slot(
    device: &wgpu::Device,
    raw: &Raw<'_>,
    size: PhysicalSize,
    layout: &Layout,
    modifier: Option<SelectedModifier>,
) -> Option<TargetSlot> {
    let created = match modifier {
        Some(selected) => create_modifier_image(raw, size, layout, selected),
        None => create_linear_image(raw, size, layout),
    }?;
    let image = created.image;
    // SAFETY: `image` was created on `raw.device` and is live here.
    let requirements = unsafe { raw.device.get_image_memory_requirements(image) };
    let Some(memory_type_index) =
        memory_type_index(&raw.memory_properties, requirements.memory_type_bits)
    else {
        log::debug!("nsh-render-wgpu: no Vulkan memory type can hold a DMA-BUF image");
        // SAFETY: `image` was created on `raw.device` and is never used
        // again after this failure path.
        unsafe { raw.device.destroy_image(image, None) };
        return None;
    };

    let mut export_info = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type_index)
        .push_next(&mut export_info)
        .push_next(&mut dedicated_info);
    // SAFETY: `allocate_info` names a compatible memory type and a dedicated
    // image allocation with DMA-BUF export enabled; `image` is live.
    let memory = match unsafe { raw.device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot allocate DMA-BUF memory: {error}");
            // SAFETY: allocation failed, so the image owns no memory and is
            // destroyed here without being used again.
            unsafe { raw.device.destroy_image(image, None) };
            return None;
        }
    };
    // SAFETY: `image` was created without memory, `memory` is a dedicated
    // allocation for it, and the offset is zero.
    if let Err(error) = unsafe { raw.device.bind_image_memory(image, memory, 0) } {
        log::debug!("nsh-render-wgpu: cannot bind DMA-BUF image memory: {error}");
        release(raw, image, memory);
        return None;
    }

    let fd_info = vk::MemoryGetFdInfoKHR::default()
        .memory(memory)
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    // SAFETY: `memory` was allocated with DMA_BUF_EXT export, and the
    // extension entry point is enabled on this device.
    let base_fd = match unsafe { raw.external_memory_fd.get_memory_fd(&fd_info) } {
        Ok(fd) if fd >= 0 => {
            // SAFETY: vkGetMemoryFdKHR returned a new non-negative descriptor
            // the caller owns on success.
            unsafe { OwnedFd::from_raw_fd(fd) }
        }
        Ok(_) => {
            log::debug!("nsh-render-wgpu: vkGetMemoryFdKHR returned an invalid descriptor");
            release(raw, image, memory);
            return None;
        }
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot export a DMA-BUF descriptor: {error}");
            release(raw, image, memory);
            return None;
        }
    };

    let min_stride = size.width.saturating_mul(layout.frame.bytes_per_texel());
    if created
        .planes
        .first()
        .is_none_or(|plane| plane.stride < min_stride || plane.stride == 0)
    {
        log::debug!("nsh-render-wgpu: DMA-BUF row pitch is shorter than {min_stride}");
        drop(base_fd);
        release(raw, image, memory);
        return None;
    }
    // Non-disjoint allocation: every plane shares the one exported
    // descriptor, duplicated per plane with its own offset and stride.
    let mut base_fd = Some(base_fd);
    let mut export_planes = Vec::with_capacity(created.planes.len());
    for plane in &created.planes {
        let fd = match base_fd.take() {
            Some(fd) => fd,
            None => match export_planes
                .first()
                .map(|first: &DmaBufExportPlane| first.fd.try_clone())
            {
                Some(Ok(fd)) => fd,
                _ => {
                    release(raw, image, memory);
                    return None;
                }
            },
        };
        export_planes.push(DmaBufExportPlane {
            fd,
            offset: plane.offset,
            stride: plane.stride,
        });
    }
    drop(base_fd);

    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("nsh-render DMA-BUF target"),
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: layout.wgpu,
        usage: wgpu::TextureUses::COLOR_TARGET,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    };
    // SAFETY: `image` is a single-level, single-layer, single-sample 2D
    // color image of `layout.wgpu`, backed by `memory`. The drop callback
    // owns both handles so they are destroyed whether wgpu adopts the
    // texture or rejects it before adoption.
    let cleanup_device = raw.device.clone();
    let drop_callback: wgpu::hal::DropCallback = Box::new(move || {
        // SAFETY: `image` and `memory` were created by this device and this
        // callback runs once when wgpu is done with them.
        unsafe {
            cleanup_device.destroy_image(image, None);
            cleanup_device.free_memory(memory, None);
        }
    });
    let hal_texture = unsafe {
        raw.hal.texture_from_raw(
            image,
            &hal_desc,
            Some(drop_callback),
            wgpu::hal::vulkan::TextureMemory::External,
        )
    };
    let validation_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let out_of_memory_scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal_scope = device.push_error_scope(wgpu::ErrorFilter::Internal);
    // SAFETY: the descriptor matches `hal_texture` and only requests render
    // attachment usage, which the image was created for.
    let texture = unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("nsh-render DMA-BUF target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: layout.wgpu,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        )
    };
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let internal_error = pollster::block_on(internal_scope.pop());
    let out_of_memory_error = pollster::block_on(out_of_memory_scope.pop());
    let validation_error = pollster::block_on(validation_scope.pop());
    if let Some(error) = validation_error.or(out_of_memory_error).or(internal_error) {
        log::debug!("nsh-render-wgpu: wgpu rejected the DMA-BUF texture: {error}");
        return None;
    }
    Some(TargetSlot {
        texture,
        view,
        msaa: None,
        size,
        in_flight: false,
        direct_presented: false,
        backing: TargetBacking::DmaBuf {
            export: DmaBufExport {
                format: layout.frame,
                modifier: created.modifier,
                planes: export_planes,
            },
            released: false,
        },
        submitted_at: None,
        presented_at: None,
        presenter_held: Default::default(),
    })
}

fn create_linear_image(raw: &Raw<'_>, size: PhysicalSize, layout: &Layout) -> Option<CreatedImage> {
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(layout.vk)
        .extent(vk::Extent3D {
            width: size.width,
            height: size.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external);
    // SAFETY: the create info is a valid 2D linear image with DMA-BUF
    // external memory; `external` lives for the call.
    let image = match unsafe { raw.device.create_image(&info, None) } {
        Ok(image) => image,
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot create a DMA-BUF image: {error}");
            return None;
        }
    };
    let subresource = vk::ImageSubresource {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        mip_level: 0,
        array_layer: 0,
    };
    // SAFETY: `image` is a live linear color image with one subresource.
    let plane = unsafe { raw.device.get_image_subresource_layout(image, subresource) };
    let (Ok(offset), Ok(stride)) = (u32::try_from(plane.offset), u32::try_from(plane.row_pitch))
    else {
        log::debug!("nsh-render-wgpu: DMA-BUF plane layout exceeds 32 bits");
        // SAFETY: the image was created here and owns no memory.
        unsafe { raw.device.destroy_image(image, None) };
        return None;
    };
    Some(CreatedImage {
        image,
        modifier: DRM_FORMAT_MOD_LINEAR,
        planes: vec![PlaneLayout { offset, stride }],
    })
}

fn create_modifier_image(
    raw: &Raw<'_>,
    size: PhysicalSize,
    layout: &Layout,
    selected: SelectedModifier,
) -> Option<CreatedImage> {
    let modifiers = [selected.modifier];
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut modifier_list =
        vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(layout.vk)
        .extent(vk::Extent3D {
            width: size.width,
            height: size.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external)
        .push_next(&mut modifier_list);
    // SAFETY: the create info is a valid 2D modifier image with DMA-BUF
    // external memory; both chained structs outlive the call.
    let image = match unsafe { raw.device.create_image(&info, None) } {
        Ok(image) => image,
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot create a modifier DMA-BUF image: {error}");
            return None;
        }
    };
    let result = (|| -> Option<(u64, Vec<PlaneLayout>)> {
        let modifier_device =
            ash::ext::image_drm_format_modifier::Device::new(raw.instance, raw.device);
        let mut properties = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: `image` is a live DRM-format-modifier image of this device
        // and the extension is enabled.
        if let Err(error) = unsafe {
            modifier_device.get_image_drm_format_modifier_properties(image, &mut properties)
        } {
            log::debug!("nsh-render-wgpu: cannot query the chosen DRM modifier: {error}");
            return None;
        }
        if properties.drm_format_modifier != selected.modifier {
            log::debug!(
                "nsh-render-wgpu: driver chose modifier {:#x} instead of {:#x}",
                properties.drm_format_modifier,
                selected.modifier
            );
            return None;
        }
        let mut planes = Vec::with_capacity(selected.plane_count as usize);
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
            // SAFETY: `image` is live and `aspect_mask` names a valid
            // memory plane for the modifier.
            let plane = unsafe { raw.device.get_image_subresource_layout(image, subresource) };
            let offset = u32::try_from(plane.offset).ok()?;
            let stride = u32::try_from(plane.row_pitch).ok()?;
            if stride == 0 {
                log::debug!("nsh-render-wgpu: modifier plane {index} has a zero stride");
                return None;
            }
            planes.push(PlaneLayout { offset, stride });
        }
        Some((properties.drm_format_modifier, planes))
    })();
    match result {
        Some((modifier, planes)) => Some(CreatedImage {
            image,
            modifier,
            planes,
        }),
        None => {
            // SAFETY: the image was created here and owns no memory yet.
            unsafe { raw.device.destroy_image(image, None) };
            None
        }
    }
}

/// The queue family that consumes exported DMA-BUF memory: the foreign
/// family when the device enabled `VK_EXT_queue_family_foreign`, otherwise
/// the external family.
pub(crate) fn external_queue_family(hal: &wgpu::hal::vulkan::Device) -> u32 {
    let foreign = hal
        .enabled_device_extensions()
        .contains(&ash::ext::queue_family_foreign::NAME);
    if foreign {
        vk::QUEUE_FAMILY_FOREIGN_EXT
    } else {
        vk::QUEUE_FAMILY_EXTERNAL
    }
}

fn dma_buf_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

/// Records the release barrier that hands an exported DMA-BUF image from
/// this device's queue family to the external consumer in `GENERAL` layout,
/// flushing the render-target writes first.
///
/// # Safety
///
/// `command` must be recording on the device's queue and `image` must be a
/// live exported image this device rendered into.
pub(crate) unsafe fn emit_release_barrier(
    hal: &wgpu::hal::vulkan::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
) {
    let own = hal.queue_family_index();
    let external = external_queue_family(hal);
    let barrier = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::empty())
        .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .new_layout(vk::ImageLayout::GENERAL)
        .src_queue_family_index(own)
        .dst_queue_family_index(external)
        .image(image)
        .subresource_range(dma_buf_subresource_range());
    // SAFETY: the caller guarantees `command` is recording with barriers
    // enabled and `image` is a live exported image of this device.
    unsafe {
        hal.raw_device().cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

/// Records the acquire barrier that takes an exported DMA-BUF image back
/// from the external consumer into this device's queue family in
/// `COLOR_ATTACHMENT_OPTIMAL` layout.
///
/// # Safety
///
/// `command` must be recording on the device's queue and `image` must be a
/// live exported image previously released to the external consumer.
pub(crate) unsafe fn emit_acquire_barrier(
    hal: &wgpu::hal::vulkan::Device,
    command: vk::CommandBuffer,
    image: vk::Image,
) {
    let own = hal.queue_family_index();
    let external = external_queue_family(hal);
    let barrier = vk::ImageMemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(
            vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        )
        .old_layout(vk::ImageLayout::GENERAL)
        .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .src_queue_family_index(external)
        .dst_queue_family_index(own)
        .image(image)
        .subresource_range(dma_buf_subresource_range());
    // SAFETY: the caller guarantees `command` is recording with barriers
    // enabled and `image` is a live exported image of this device.
    unsafe {
        hal.raw_device().cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

/// Records a DMA-BUF release (`GENERAL`) or acquire
/// (`COLOR_ATTACHMENT_OPTIMAL`) barrier into a raw-only command encoder.
///
/// wgpu forbids mixing the raw HAL encoding API with the wgpu encoding API
/// on one [`wgpu::CommandEncoder`], so callers pass an encoder that records
/// nothing else.
pub(crate) fn record_barrier(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    image: vk::Image,
    release: bool,
) {
    // SAFETY: this only queries the device backend type; DMA-BUF slots are
    // only built on a Vulkan device.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() };
    let Some(hal) = hal.as_deref() else {
        return;
    };
    // SAFETY: `device` is a live Vulkan device and the encoder belongs to
    // it; the HAL encoder is only used while `encoder` is exclusively
    // borrowed, and only raw barrier calls are issued on it. The encoder is
    // recording and the command buffer handle is passed directly to the
    // barrier record call; `image` is the live exported texture's Vulkan
    // image on this device's queue.
    unsafe {
        encoder.as_hal_mut::<wgpu::hal::api::Vulkan, _, _>(|hal_encoder| {
            let Some(hal_encoder) = hal_encoder else {
                return;
            };
            let command = hal_encoder.raw_handle();
            if release {
                emit_release_barrier(hal, command, image);
            } else {
                emit_acquire_barrier(hal, command, image);
            }
        });
    }
}

fn release(raw: &Raw<'_>, image: vk::Image, memory: vk::DeviceMemory) {
    // SAFETY: `image` is live and bound to `memory`; destroy the image
    // before freeing the memory it uses.
    unsafe {
        raw.device.destroy_image(image, None);
        raw.device.free_memory(memory, None);
    }
}

/// Prefers a device-local Vulkan memory type among those the image accepts.
fn memory_type_index(properties: &vk::PhysicalDeviceMemoryProperties, bits: u32) -> Option<u32> {
    properties
        .memory_types_as_slice()
        .iter()
        .enumerate()
        .filter(|(index, _)| bits & (1_u32 << index) != 0)
        .min_by_key(|(_, memory)| {
            !memory
                .property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
        .map(|(index, _)| index as u32)
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::net::UnixStream;

    use crate::{EventSink, WgpuDeviceDomain, WgpuOptions};

    use super::*;

    fn test_context() -> crate::WgpuContext {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..WgpuOptions::default()
        });
        let events: EventSink = std::sync::Arc::new(|_| {});
        domain.acquire(0, events).expect("test device")
    }

    fn test_export(stride: u32) -> DmaBufExport {
        let (stream, _peer) = UnixStream::pair().expect("socket pair");
        DmaBufExport {
            format: FrameFormat::Rgba8,
            modifier: DRM_FORMAT_MOD_LINEAR,
            planes: vec![DmaBufExportPlane {
                fd: stream.as_fd().try_clone_to_owned().expect("duplicate fd"),
                offset: 0,
                stride,
            }],
        }
    }

    #[test]
    fn a_dmabuf_export_builds_a_contract_frame_with_a_duplicated_descriptor() {
        let export = test_export(64 * 4);
        let frame = export
            .frame(
                PhysicalSize::new(64, 32),
                ColorSpace::Srgb,
                AlphaMode::Premultiplied,
            )
            .expect("a valid DMA-BUF frame");
        assert_eq!(frame.size(), PhysicalSize::new(64, 32));
        assert_eq!(frame.format(), FrameFormat::Rgba8);
        assert_eq!(frame.color_space(), ColorSpace::Srgb);
        assert_eq!(frame.alpha(), AlphaMode::Premultiplied);
        assert_eq!(frame.modifier(), DRM_FORMAT_MOD_LINEAR);
        assert_eq!(frame.planes().len(), 1);
        assert_eq!(frame.planes()[0].offset(), 0);
        assert_eq!(frame.planes()[0].stride(), 64 * 4);
        assert_ne!(
            frame.planes()[0].fd().as_raw_fd(),
            export.planes[0].fd.as_raw_fd(),
            "each frame owns its own descriptor"
        );
        // The frame validates and the duplicated descriptor is independent.
        let cloned = frame.planes()[0].fd().try_clone().expect("live descriptor");
        assert_ne!(cloned.as_raw_fd(), export.planes[0].fd.as_raw_fd());
    }

    #[test]
    fn a_multi_plane_dmabuf_export_builds_one_plane_per_entry() {
        let (stream, _peer) = UnixStream::pair().expect("socket pair");
        let first = stream.as_fd().try_clone_to_owned().expect("duplicate fd");
        let (second_stream, _second_peer) = UnixStream::pair().expect("socket pair");
        let second = second_stream
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate fd");
        let export = DmaBufExport {
            format: FrameFormat::Bgra8,
            modifier: 0x1000,
            planes: vec![
                DmaBufExportPlane {
                    fd: first,
                    offset: 0,
                    stride: 256,
                },
                DmaBufExportPlane {
                    fd: second,
                    offset: 4096,
                    stride: 128,
                },
            ],
        };
        let frame = export
            .frame(
                PhysicalSize::new(64, 32),
                ColorSpace::Srgb,
                AlphaMode::Opaque,
            )
            .expect("a valid two-plane frame");
        assert_eq!(frame.format(), FrameFormat::Bgra8);
        assert_eq!(frame.modifier(), 0x1000);
        assert_eq!(frame.planes().len(), 2);
        assert_eq!(frame.planes()[1].offset(), 4096);
        assert_eq!(frame.planes()[1].stride(), 128);
    }

    #[test]
    fn modifier_selection_intersects_display_non_linear_modifiers_or_falls_back() {
        let driver = [(DRM_FORMAT_MOD_LINEAR, 1), (0x1000, 1), (0x2000, 2)];
        assert!(select_modifier(&driver, &[]).is_none());
        assert!(select_modifier(&driver, &[DRM_FORMAT_MOD_LINEAR]).is_none());
        assert!(select_modifier(&driver, &[0x3000]).is_none());
        let selected = select_modifier(&driver, &[0x2000, 0x1000]).expect("a matching modifier");
        assert_eq!(selected.modifier, 0x2000);
        assert_eq!(selected.plane_count, 2);
        let selected = select_modifier(&driver, &[0x3000, 0x1000]).expect("a matching modifier");
        assert_eq!(selected.modifier, 0x1000);
        assert_eq!(selected.plane_count, 1);
        let selected = select_modifier(&driver, &[0x2000]).expect("the second modifier");
        assert_eq!(selected.modifier, 0x2000);
        assert_eq!(selected.plane_count, 2);
        // A modifier with more than four planes is never selected.
        let too_many = [(0x1000, 5)];
        assert!(select_modifier(&too_many, &[0x1000]).is_none());
    }

    #[test]
    fn a_short_dmabuf_stride_is_rejected_when_building_the_frame() {
        let export = test_export(64 * 4 - 4);
        let error = export
            .frame(
                PhysicalSize::new(64, 32),
                ColorSpace::Srgb,
                AlphaMode::Opaque,
            )
            .expect_err("a short row stride is invalid");
        assert_eq!(error.code, codes::INVALID_OPERATION);
    }

    #[test]
    fn only_rgba8_and_bgra8_have_a_dmabuf_layout() {
        let rgba = layout(wgpu::TextureFormat::Rgba8Unorm).expect("RGBA8 layout");
        assert_eq!(rgba.vk, vk::Format::R8G8B8A8_UNORM);
        assert_eq!(rgba.frame, FrameFormat::Rgba8);
        let bgra = layout(wgpu::TextureFormat::Bgra8Unorm).expect("BGRA8 layout");
        assert_eq!(bgra.vk, vk::Format::B8G8R8A8_UNORM);
        assert_eq!(bgra.frame, FrameFormat::Bgra8);
        assert!(layout(wgpu::TextureFormat::Rgba16Float).is_none());
        assert!(layout(wgpu::TextureFormat::R8Unorm).is_none());
    }

    #[test]
    fn a_device_local_memory_type_is_preferred() {
        let properties = vk::PhysicalDeviceMemoryProperties::default().memory_types(&[
            vk::MemoryType {
                property_flags: vk::MemoryPropertyFlags::HOST_VISIBLE,
                heap_index: 0,
            },
            vk::MemoryType {
                property_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,
                heap_index: 0,
            },
        ]);
        assert_eq!(memory_type_index(&properties, 0b11), Some(1));
        assert_eq!(memory_type_index(&properties, 0b01), Some(0));
        assert_eq!(memory_type_index(&properties, 0b100), None);
    }

    /// On a device that can export a DMA-BUF image, every slot is an exported
    /// linear image; on one that cannot (a container without DRM, a GL
    /// device), the pool falls back to readback and reports it truthfully.
    #[test]
    fn the_vulkan_pool_exports_dmabuf_or_falls_back_to_readback() {
        let cx = test_context();
        let size = PhysicalSize::new(64, 64);
        let Some(slots) = slots(&cx.device, size, cx.target_format(), 2, &[]) else {
            let pool =
                super::super::TargetPool::build(&cx.device, size, &cx.capabilities(), false, 2)
                    .expect("a fallback readback pool");
            assert_eq!(pool.plan(), super::super::PoolPlan::Readback);
            assert_eq!(
                pool.facts().present_mode,
                nsh_render_core::PresentMode::Readback
            );
            return;
        };
        assert_eq!(slots.len(), 2);
        for slot in &slots {
            let TargetBacking::DmaBuf { export, .. } = &slot.backing else {
                panic!("a DMA-BUF slot carries its export");
            };
            assert_eq!(export.format, FrameFormat::Rgba8);
            assert!(!export.planes.is_empty() && export.planes.len() <= 4);
            assert!(export.planes[0].stride >= size.width * 4);
            let duplicate = export.planes[0]
                .fd
                .try_clone()
                .expect("duplicate the exported fd");
            assert_ne!(duplicate.as_raw_fd(), export.planes[0].fd.as_raw_fd());
        }
    }

    #[test]
    fn dmabuf_export_negotiates_bgra_format() {
        let cx = test_context();
        let size = PhysicalSize::new(64, 64);
        let Some(slots) = slots(&cx.device, size, wgpu::TextureFormat::Bgra8Unorm, 1, &[]) else {
            eprintln!("skipped: BGRA8 DMA-BUF export is unavailable on this Vulkan device");
            return;
        };
        let TargetBacking::DmaBuf { export, .. } = &slots[0].backing else {
            panic!("a DMA-BUF slot carries its export");
        };
        assert_eq!(export.format, FrameFormat::Bgra8);
    }

    #[test]
    fn an_unadvertised_modifier_falls_back_to_linear() {
        let cx = test_context();
        let size = PhysicalSize::new(64, 64);
        let Some(slots) = slots(&cx.device, size, cx.target_format(), 1, &[0xdead_beef]) else {
            eprintln!("skipped: DMA-BUF export is unavailable on this Vulkan device");
            return;
        };
        let TargetBacking::DmaBuf { export, .. } = &slots[0].backing else {
            panic!("a DMA-BUF slot carries its export");
        };
        assert_eq!(
            export.modifier, DRM_FORMAT_MOD_LINEAR,
            "a modifier the display did not advertise is never exported"
        );
    }

    #[test]
    fn disabling_dmabuf_export_builds_the_readback_fallback_pool() {
        let cx = test_context();
        let size = PhysicalSize::new(64, 64);
        let pool = super::super::TargetPool::build_with_dmabuf(
            &cx.device,
            size,
            &cx.capabilities(),
            false,
            2,
            false,
            &[],
        )
        .expect("a readback fallback pool");
        assert_eq!(pool.plan(), super::super::PoolPlan::Readback);
        assert_eq!(
            pool.facts().present_mode,
            nsh_render_core::PresentMode::Readback
        );
        assert!(!pool.facts().zero_copy);
    }

    fn slot_image(slot: &TargetSlot) -> vk::Image {
        // SAFETY: this only queries the device backend's texture type.
        let hal_texture =
            unsafe { slot.texture.as_hal::<wgpu::hal::api::Vulkan>() }.expect("Vulkan texture");
        // SAFETY: the texture is alive and only the raw handle is read.
        unsafe { hal_texture.raw_handle() }
    }

    /// Renders one clear frame through the same three-command-buffer pattern
    /// the worker uses: raw acquire barrier (reuse only), wgpu scene work,
    /// raw release barrier.
    fn render_clear_frame(
        cx: &crate::WgpuContext,
        slot: &TargetSlot,
        image: vk::Image,
        acquire: bool,
        clear: wgpu::Color,
    ) {
        let mut commands = Vec::new();
        if acquire {
            let mut encoder = cx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("DMA-BUF acquire"),
                });
            record_barrier(&cx.device, &mut encoder, image, false);
            commands.push(encoder.finish());
        }
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("DMA-BUF clear"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("DMA-BUF clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &slot.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &slot.texture,
                selector: None,
                state: wgpu::TextureUses::COLOR_TARGET,
            }),
        );
        commands.push(encoder.finish());
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("DMA-BUF release"),
            });
        record_barrier(&cx.device, &mut encoder, image, true);
        commands.push(encoder.finish());
        cx.queue.submit(commands);
        cx.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("the device completes the frame");
    }

    fn mapped_pixels(export: &DmaBufExport, size: PhysicalSize) -> Option<Vec<u8>> {
        let _ = export.modifier;
        let plane = &export.planes[0];
        let width = size.width as usize;
        let height = size.height as usize;
        let offset = plane.offset as usize;
        let stride = plane.stride as usize;
        let length = offset + stride * (height - 1) + width * 4;
        // SAFETY: `plane.fd` is live and describes the linear image whose
        // memory covers `length` bytes; the mapping is read-only and shared.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                plane.fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::EACCES | libc::ENODEV)
            ) {
                eprintln!("skipping DMA-BUF mmap check: {error}");
                return None;
            }
            panic!("the exported DMA-BUF memory maps: {error}");
        }
        dmabuf_sync(plane.fd.as_raw_fd(), DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        // SAFETY: `mmap` returned a valid mapping of `length` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), length) };
        let mut pixels = vec![0_u8; width * height * 4];
        for y in 0..height {
            let start = offset + y * stride;
            pixels[y * width * 4..(y + 1) * width * 4]
                .copy_from_slice(&bytes[start..start + width * 4]);
        }
        dmabuf_sync(plane.fd.as_raw_fd(), DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        // SAFETY: unmaps the mapping created above with the same pointer and length.
        assert_eq!(unsafe { libc::munmap(mapped, length) }, 0);
        Some(pixels)
    }

    fn assert_clear(pixels: &[u8], expected: [u8; 4]) {
        let first = &pixels[..4];
        let last = &pixels[pixels.len() - 4..];
        for (actual, expected) in first.iter().zip(expected) {
            assert!(
                actual.abs_diff(expected) <= 1,
                "first pixel {first:?} differs from the clear colour {expected}"
            );
        }
        for (actual, expected) in last.iter().zip(expected) {
            assert!(
                actual.abs_diff(expected) <= 1,
                "last-row pixel {last:?} differs from the clear colour {expected}"
            );
        }
    }

    /// Renders a clear colour into a DMA-BUF-backed slot through separate
    /// acquire/release encoders, reads the pixels back from the exported
    /// descriptor, and reuses the slot for a second frame to exercise both
    /// external barriers.
    #[test]
    fn a_dmabuf_slot_renders_into_its_exported_memory() {
        let cx = test_context();
        let size = PhysicalSize::new(64, 64);
        let Some(slots) = slots(&cx.device, size, cx.target_format(), 1, &[]) else {
            eprintln!("DMA-BUF export unavailable on this Vulkan device; skipping the round trip");
            return;
        };
        let slot = &slots[0];
        let TargetBacking::DmaBuf { export, .. } = &slot.backing else {
            panic!("a DMA-BUF slot carries its export");
        };
        let image = slot_image(slot);
        render_clear_frame(
            &cx,
            slot,
            image,
            false,
            wgpu::Color {
                r: 0.25,
                g: 0.5,
                b: 0.75,
                a: 1.0,
            },
        );
        let Some(first) = mapped_pixels(export, size) else {
            return;
        };
        assert_clear(&first, [64, 128, 191, 255]);

        render_clear_frame(
            &cx,
            slot,
            image,
            true,
            wgpu::Color {
                r: 0.75,
                g: 0.5,
                b: 0.25,
                a: 1.0,
            },
        );
        let second = mapped_pixels(export, size).expect("the reused slot maps");
        assert_clear(&second, [191, 128, 64, 255]);
    }

    #[test]
    fn a_sync_fd_semaphore_exports_or_reports_unsupported() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..WgpuOptions::default()
        });
        let events: EventSink = std::sync::Arc::new(|_| {});
        let Ok(cx) = domain.acquire(0, events) else {
            eprintln!("skipped: no test device");
            return;
        };
        let Some(reaper) = sync_fd_reaper(&cx.device) else {
            eprintln!("skipped: this Vulkan device cannot export SYNC_FD semaphores");
            return;
        };
        let Some(semaphore) = create_export_semaphore(&cx.device) else {
            panic!("a supported device creates an exportable semaphore");
        };
        let semaphore_id = reaper.hold(semaphore);
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sync fd export test"),
            });
        let texture = cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("sync fd export target"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("sync fd export clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        let commands = [encoder.finish()];
        let accepted = {
            let _guard = cx
                .submit_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let accepted = add_queue_signal_semaphore(&cx.queue, semaphore);
            if accepted {
                cx.queue.submit(commands);
            }
            accepted
        };
        let exported = if accepted {
            export_sync_fd(&cx.device, semaphore)
        } else {
            SyncFdExport::Failed
        };
        let exported_ok = matches!(
            exported,
            SyncFdExport::Fd(_) | SyncFdExport::AlreadySignaled
        );
        drop(exported);
        // Wait for the GPU work before any assertion can panic and drop the
        // reaper while a submission still references its semaphore.
        let _ = cx.device.poll(wgpu::PollType::wait_indefinitely());
        reaper.release(semaphore_id);
        assert!(accepted, "the test queue is a Vulkan queue");
        assert!(
            exported_ok,
            "a signalled exportable semaphore yields an fd or reports already signaled"
        );
        assert!(!reaper.has_pending());
    }

    const DMA_BUF_SYNC_READ: u64 = 1 << 0;
    const DMA_BUF_SYNC_START: u64 = 0 << 2;
    const DMA_BUF_SYNC_END: u64 = 1 << 2;
    /// `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0, struct dma_buf_sync)`).
    const DMA_BUF_IOCTL_SYNC: libc::Ioctl = 0x4008_6200 as libc::Ioctl;

    #[repr(C)]
    struct DmaBufSync {
        flags: u64,
    }

    fn dmabuf_sync(fd: std::os::fd::RawFd, flags: u64) {
        let sync = DmaBufSync { flags };
        loop {
            // SAFETY: `fd` is a live DMA-BUF descriptor and `sync` is a
            // fully initialised request for DMA_BUF_IOCTL_SYNC.
            let result = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync) };
            if result == 0 {
                return;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("DMA_BUF_IOCTL_SYNC failed: {error}");
            return;
        }
    }
}
