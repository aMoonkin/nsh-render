//! Stage 2 host-target import and its generation-keyed cache.
//!
//! A renderer built with [`VulkanRenderer::new_for_targets`] does not own
//! presentation memory. It acquires a slot from the host's
//! [`Targets`](nsh_render::Targets) pool, imports the platform object behind
//! [`TargetHandle`] into a Vulkan image, draws into it and submits the lease
//! back. Importing is not free — an IOSurface or NT handle is validated and
//! bound once — so the imported image, view and framebuffer are cached per
//! `(pool_generation, slot_index)` and reused frame after frame.
//!
//! # Generations
//!
//! A resize or a host device rebuild bumps the pool's `pool_generation`.
//! The first acquire of a new generation waits for the device to idle,
//! destroys every cached import of the old one and (on Windows) the timeline
//! semaphore imported from the old generation's produced fence, then starts
//! empty. Destroying a generation never touches the host `IOSurfaceRef` or
//! NT handle: both belong to the host pool, which keeps them alive through
//! the lease and owns closing them.
//!
//! # Synchronisation
//!
//! Stage 2 records into one command buffer, gated by one local
//! `vk::Fence`:
//!
//! - **macOS** waits the local fence on the render thread, so the imported
//!   IOSurface is ready before the lease is submitted, and reports
//!   [`TargetCompletion::ready`].
//! - **Windows** signals the host's produced fence through a timeline
//!   semaphore imported once per generation and reports
//!   [`TargetCompletion::fence`]. The local fence only gates command-buffer
//!   reuse on the next frame and `device_wait_idle` on teardown, so this
//!   thread never blocks on the presentation side.
//!
//! A local fence is deliberately not the host's: the host may still be
//! reading the previous frame on another slot, and a slot is only handed out
//! once the host's own pool has observed its consumed signal.

use ash::vk;
use nsh_render::{PhysicalSize, TargetCompletion};

#[cfg(target_vendor = "apple")]
use std::ffi::c_void;
#[cfg(target_vendor = "apple")]
use std::ptr::NonNull;

#[cfg(target_os = "windows")]
use std::ffi::c_void;

#[cfg(target_vendor = "apple")]
use super::create_surface_image_from_raw;
#[cfg(target_os = "windows")]
use super::find_memory_type;
use super::{CLEAR_COLOR, RendererError, allocate_command_buffer};

/// The device generation this source reports on every completion. One
/// renderer instance is one generation; a rebuilt host pool does not
/// recreate the Vulkan device.
const SOURCE_GENERATION: u64 = 1;

/// One imported host slot: the image aliasing the host's pixels and the
/// attachments the stage 2 render pass needs.
struct ImportedSlot {
    /// The extent the image was imported at.
    size: PhysicalSize,
    image: vk::Image,
    memory: vk::DeviceMemory,
    image_view: vk::ImageView,
    framebuffer: vk::Framebuffer,
}

/// The stage 2 import cache and the one command buffer/fence pair that
/// draws into host-owned targets.
pub(crate) struct HostTargetsCache {
    /// A clone used only to tear resources down in [`Drop`]; the renderer
    /// drops this cache before it destroys the device it came from.
    device: ash::Device,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    command_pool: vk::CommandPool,
    /// The Vulkan format the host granted.
    format: vk::Format,
    /// The command buffer one stage 2 frame records into.
    command: vk::CommandBuffer,
    /// The local fence gating command-buffer reuse.
    fence: vk::Fence,
    /// The pool generation the cache belongs to, absent before the first
    /// import.
    pool_generation: Option<u64>,
    /// The extent the current generation was imported at.
    size: PhysicalSize,
    /// One imported slot per host `slot_index`.
    slots: Vec<Option<ImportedSlot>>,
    /// The timeline semaphore imported from the host's produced fence, once
    /// per pool generation. The host owns the NT handle; this is our Vulkan
    /// view of it.
    #[cfg(target_os = "windows")]
    produced_semaphore: Option<vk::Semaphore>,
    /// Whether a submission still uses the command buffer and local fence.
    in_flight: bool,
}

impl HostTargetsCache {
    /// Allocates the one stage 2 command buffer and its local fence.
    pub(crate) fn new(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        command_pool: vk::CommandPool,
        format: vk::Format,
    ) -> Result<Self, RendererError> {
        let command = allocate_command_buffer(device, command_pool)?;
        // SAFETY: the fence belongs to this device and starts unsignalled.
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(RendererError::from)?;
        Ok(Self {
            device: device.clone(),
            instance: instance.clone(),
            physical_device,
            command_pool,
            format,
            command,
            fence,
            pool_generation: None,
            size: PhysicalSize::default(),
            slots: Vec::new(),
            #[cfg(target_os = "windows")]
            produced_semaphore: None,
            in_flight: false,
        })
    }

    /// The extent the current generation was imported at.
    pub(crate) fn size(&self) -> PhysicalSize {
        self.size
    }

    /// Moves the cache to `generation`, destroying the previous
    /// generation's imports first.
    ///
    /// A generation change is a resize or a host device rebuild: every
    /// cached image describes a host object the pool no longer hands out,
    /// so it is destroyed after the device idles.
    pub(crate) fn prepare_generation(
        &mut self,
        device: &ash::Device,
        generation: u64,
        size: PhysicalSize,
    ) -> Result<(), RendererError> {
        if self.pool_generation == Some(generation) {
            // A host that reuses a generation for a different extent would
            // hand out mismatched slots; re-import them defensively.
            if self.size != size {
                // SAFETY: no submission may reference the old imports after
                // the device reports idle.
                let _ = unsafe { device.device_wait_idle() };
                self.clear_imports(device);
                self.size = size;
            }
            return Ok(());
        }
        if self.pool_generation.is_some() {
            // SAFETY: no submission may reference the old imports after the
            // device reports idle.
            let _ = unsafe { device.device_wait_idle() };
            self.clear_imports(device);
        }
        self.pool_generation = Some(generation);
        self.size = size;
        Ok(())
    }

    /// Switches the imported images to a new granted format, rebuilding the
    /// render pass and pipeline outside the cache. The caller passes the
    /// replacement pair in, so a failure before this call leaves the old
    /// pair intact.
    pub(crate) fn switch_format(&mut self, device: &ash::Device, format: vk::Format) {
        // SAFETY: the caller waited for the device to idle; no slot uses the
        // old render pass after this.
        let _ = unsafe { device.device_wait_idle() };
        self.clear_imports(device);
        self.format = format;
    }

    /// The framebuffer of `slot`, imported on a cache miss.
    ///
    /// Iterator: off Windows every import path returns a framebuffer; the
    /// Windows arm is compiled in by cfg so no unreachable match is needed.
    fn framebuffer(&self, slot: usize) -> Result<vk::Framebuffer, RendererError> {
        self.slots
            .get(slot)
            .and_then(Option::as_ref)
            .map(|imported| imported.framebuffer)
            .ok_or_else(|| RendererError(format!("host target slot {slot} was not imported")))
    }

    /// Whether `slot` already aliases `size` in the current generation.
    fn slot_matches(&self, slot: usize, size: PhysicalSize) -> bool {
        self.slots
            .get(slot)
            .and_then(Option::as_ref)
            .is_some_and(|imported| imported.size == size)
    }

    /// Imports the IOSurface behind `surface` into `slot` unless a matching
    /// import already exists.
    #[cfg(target_vendor = "apple")]
    pub(crate) fn ensure_apple_slot(
        &mut self,
        device: &ash::Device,
        render_pass: vk::RenderPass,
        slot: usize,
        size: PhysicalSize,
        surface: NonNull<c_void>,
    ) -> Result<(), RendererError> {
        if self.slot_matches(slot, size) {
            return Ok(());
        }
        let extent = extent_of(size);
        // SAFETY: `surface` is the live IOSurface the acquired lease holds
        // for the duration of the render, matches the granted extent and
        // format, and is not retained here — the host pool owns it.
        let (image, memory) = create_surface_image_from_raw(
            &self.instance,
            self.physical_device,
            device,
            extent,
            self.format,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
            surface.as_ptr() as vk::IOSurfaceRef,
        )?;
        self.store_slot(device, render_pass, slot, size, image, memory)
    }

    /// Imports the shared D3D12 texture behind `texture_handle` into `slot`,
    /// and the produced fence into the generation's timeline semaphore.
    ///
    /// Both NT handles stay owned by the host pool: importing never takes
    /// ownership and must never close them.
    #[cfg(target_os = "windows")]
    pub(crate) fn ensure_windows_slot(
        &mut self,
        device: &ash::Device,
        render_pass: vk::RenderPass,
        slot: usize,
        size: PhysicalSize,
        texture_handle: *mut c_void,
        produced_fence: *mut c_void,
    ) -> Result<(), RendererError> {
        self.ensure_produced_semaphore(device, produced_fence)?;
        if self.slot_matches(slot, size) {
            return Ok(());
        }
        let extent = extent_of(size);
        let mut external =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(super::D3D12_RESOURCE);
        let create_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(self.format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external);
        // SAFETY: the create info is fully initialised and names the D3D12
        // resource handle type the host exported.
        let image = match unsafe { device.create_image(&create_info, None) } {
            Ok(image) => image,
            Err(error) => return Err(RendererError::from(error)),
        };
        // SAFETY: the image was just created by this device.
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        let win32 = ash::khr::external_memory_win32::Device::new(&self.instance, device);
        let mut handle_properties = vk::MemoryWin32HandlePropertiesKHR::default();
        // SAFETY: a live NT handle the host lease keeps open until submit,
        // and an initialised output structure.
        if let Err(error) = unsafe {
            win32.get_memory_win32_handle_properties(
                super::D3D12_RESOURCE,
                texture_handle as vk::HANDLE,
                &mut handle_properties,
            )
        } {
            // SAFETY: the image owns no memory yet.
            unsafe { device.destroy_image(image, None) };
            return Err(RendererError::from(error));
        }
        let compatible = handle_properties.memory_type_bits & requirements.memory_type_bits;
        let memory_type = match self.import_memory_type(compatible) {
            Ok(memory_type) => memory_type,
            Err(error) => {
                // SAFETY: the image owns no memory yet.
                unsafe { device.destroy_image(image, None) };
                return Err(error);
            }
        };
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import = vk::ImportMemoryWin32HandleInfoKHR::default()
            .handle_type(super::D3D12_RESOURCE)
            .handle(texture_handle as vk::HANDLE);
        let allocate_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type)
            .push_next(&mut dedicated)
            .push_next(&mut import);
        // SAFETY: the requirements came from this image, the memory type is
        // in the driver-reported intersection, and the allocation adopts the
        // host's NT handle without taking ownership of it.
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
            // SAFETY: both objects were created here and are not in use.
            unsafe {
                device.free_memory(memory, None);
                device.destroy_image(image, None);
            }
            return Err(RendererError::from(error));
        }
        self.store_slot(device, render_pass, slot, size, image, memory)
    }

    /// Creates the view and framebuffer for an imported image and caches it.
    fn store_slot(
        &mut self,
        device: &ash::Device,
        render_pass: vk::RenderPass,
        slot: usize,
        size: PhysicalSize,
        image: vk::Image,
        memory: vk::DeviceMemory,
    ) -> Result<(), RendererError> {
        let (image_view, framebuffer) =
            match create_host_attachments(device, render_pass, image, self.format, size) {
                Ok(attachments) => attachments,
                Err(error) => {
                    // SAFETY: the image and memory were created here and are
                    // not in use.
                    unsafe {
                        device.free_memory(memory, None);
                        device.destroy_image(image, None);
                    }
                    return Err(error);
                }
            };
        // A defensively re-imported slot replaces the old one; nothing is in
        // use because the caller waited for idle first.
        if let Some(previous) = self.slots.get_mut(slot).and_then(Option::take) {
            destroy_imported(device, previous);
        }
        if self.slots.len() <= slot {
            self.slots.resize_with(slot + 1, || None);
        }
        self.slots[slot] = Some(ImportedSlot {
            size,
            image,
            memory,
            image_view,
            framebuffer,
        });
        Ok(())
    }

    /// Imports `produced_fence` into a timeline semaphore once per
    /// generation.
    #[cfg(target_os = "windows")]
    fn ensure_produced_semaphore(
        &mut self,
        device: &ash::Device,
        produced_fence: *mut c_void,
    ) -> Result<(), RendererError> {
        if self.produced_semaphore.is_some() {
            return Ok(());
        }
        let semaphore = super::create_timeline_semaphore(device)?;
        let win32 = ash::khr::external_semaphore_win32::Device::new(&self.instance, device);
        let import_info = vk::ImportSemaphoreWin32HandleInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE)
            .handle(produced_fence as vk::HANDLE);
        // SAFETY: a live timeline semaphore this generation owns and a live
        // fence NT handle the host owns; importing is non-owning.
        if let Err(error) = unsafe { win32.import_semaphore_win32_handle(&import_info) } {
            // SAFETY: created here and not imported.
            unsafe { device.destroy_semaphore(semaphore, None) };
            return Err(RendererError::from(error));
        }
        self.produced_semaphore = Some(semaphore);
        Ok(())
    }

    /// Picks a memory type from the driver-reported intersection, preferring
    /// device-local memory and falling back to whatever remains (so WARP and
    /// integrated adapters work too).
    #[cfg(target_os = "windows")]
    fn import_memory_type(&self, type_bits: u32) -> Result<u32, RendererError> {
        find_memory_type(
            &self.instance,
            self.physical_device,
            type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|_| {
            find_memory_type(
                &self.instance,
                self.physical_device,
                type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        })
        .map_err(|_| {
            RendererError("the host's shared texture has no usable Vulkan memory type".to_owned())
        })
    }

    /// Records the triangle into `slot`'s framebuffer and submits it.
    ///
    /// On Windows `signal_value` is this frame's produced-fence value; the
    /// submission signals the imported timeline semaphore at it and returns
    /// a fence completion without waiting. On macOS the submission is waited
    /// on here and reported ready.
    // The parameters are the renderer's fixed pipeline objects plus the
    // slot and angle; grouping them would only rename the list.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_and_submit(
        &mut self,
        device: &ash::Device,
        queue: vk::Queue,
        render_pass: vk::RenderPass,
        pipeline: vk::Pipeline,
        pipeline_layout: vk::PipelineLayout,
        vertex_buffer: vk::Buffer,
        slot: usize,
        angle: f32,
        signal_value: Option<u64>,
    ) -> Result<TargetCompletion, RendererError> {
        // Reusing the command buffer requires the previous submission to be
        // done; the host's slot rules are independent of this local gate.
        if self.in_flight {
            // SAFETY: a fence this cache signalled in an earlier submit.
            unsafe { device.wait_for_fences(&[self.fence], true, u64::MAX) }
                .map_err(RendererError::from)?;
            self.in_flight = false;
        }
        // SAFETY: the fence is unsignalled after the wait above, or was
        // created unsignalled and never used.
        unsafe { device.reset_fences(&[self.fence]) }.map_err(RendererError::from)?;

        let framebuffer = self.framebuffer(slot)?;
        let size = self.size;
        let (width, height) = (size.width, size.height);
        let command = self.command;
        // SAFETY: the command buffer is not recording; the pool was created
        // with `RESET_COMMAND_BUFFER` and the previous submission completed.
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

        let clear_values = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: CLEAR_COLOR,
            },
        }];
        let render_area = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D { width, height },
        };
        let begin_render_pass = vk::RenderPassBeginInfo::default()
            .render_pass(render_pass)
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

        // SAFETY: the command buffer is recording, every handle belongs to
        // this device, and the submission below waits on or tracks it.
        unsafe {
            device.cmd_begin_render_pass(command, &begin_render_pass, vk::SubpassContents::INLINE);
            device.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, pipeline);
            device.cmd_set_viewport(command, 0, std::slice::from_ref(&viewport));
            device.cmd_set_scissor(command, 0, std::slice::from_ref(&render_area));
            device.cmd_bind_vertex_buffers(command, 0, &[vertex_buffer], &[0]);
            device.cmd_push_constants(
                command,
                pipeline_layout,
                vk::ShaderStageFlags::VERTEX,
                0,
                &push_constants,
            );
            device.cmd_draw(command, 3, 1, 0, 0);
            device.cmd_end_render_pass(command);
            device
                .end_command_buffer(command)
                .map_err(RendererError::from)?;
        }

        let command_buffers = [command];
        #[cfg(target_os = "windows")]
        {
            let produced = self.produced_semaphore.ok_or_else(|| {
                RendererError("the host's produced fence was not imported".to_owned())
            })?;
            let value = signal_value.ok_or_else(|| {
                RendererError("the host target carried no produced fence value".to_owned())
            })?;
            let values = [value];
            let mut timeline =
                vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&values);
            let signal_semaphores = [produced];
            let submit = vk::SubmitInfo::default()
                .command_buffers(&command_buffers)
                .signal_semaphores(&signal_semaphores)
                .push_next(&mut timeline);
            // SAFETY: the command buffer is recorded; the timeline signal
            // value is the host lease's and strictly increases per frame.
            unsafe {
                device
                    .queue_submit(queue, std::slice::from_ref(&submit), self.fence)
                    .map_err(RendererError::from)?;
            }
            self.in_flight = true;
            Ok(TargetCompletion::fence(SOURCE_GENERATION, value))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = signal_value;
            let submit = vk::SubmitInfo::default().command_buffers(&command_buffers);
            // SAFETY: the command buffer is recorded; the fence is waited on
            // on this render thread before the lease is submitted.
            unsafe {
                device
                    .queue_submit(queue, std::slice::from_ref(&submit), self.fence)
                    .map_err(RendererError::from)?;
                device
                    .wait_for_fences(&[self.fence], true, u64::MAX)
                    .map_err(RendererError::from)?;
                device
                    .reset_fences(&[self.fence])
                    .map_err(RendererError::from)?;
            }
            Ok(TargetCompletion::ready(SOURCE_GENERATION))
        }
    }

    /// Destroys every import and the generation's timeline semaphore. The
    /// caller must have waited for the device to idle.
    fn clear_imports(&mut self, device: &ash::Device) {
        for imported in self.slots.drain(..).flatten() {
            destroy_imported(device, imported);
        }
        #[cfg(target_os = "windows")]
        if let Some(semaphore) = self.produced_semaphore.take() {
            // SAFETY: the caller guarantees no submission references it.
            unsafe { device.destroy_semaphore(semaphore, None) };
        }
        self.in_flight = false;
    }
}

impl Drop for HostTargetsCache {
    fn drop(&mut self) {
        let device = self.device.clone();
        // SAFETY: the renderer calls `device_wait_idle` before dropping the
        // cache, and this device clone is still valid at that point. Every
        // handle was created by that device.
        unsafe {
            let _ = device.device_wait_idle();
            self.clear_imports(&device);
            device.free_command_buffers(self.command_pool, &[self.command]);
            device.destroy_fence(self.fence, None);
        }
    }
}

/// Creates the view and framebuffer of one imported image.
fn create_host_attachments(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    image: vk::Image,
    format: vk::Format,
    size: PhysicalSize,
) -> Result<(vk::ImageView, vk::Framebuffer), RendererError> {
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
        Err(error) => return Err(RendererError::from(error)),
    };
    let attachments = [image_view];
    let framebuffer_info = vk::FramebufferCreateInfo::default()
        .render_pass(render_pass)
        .attachments(&attachments)
        .width(size.width)
        .height(size.height)
        .layers(1);
    // SAFETY: the attachment matches the render pass's only attachment.
    match unsafe { device.create_framebuffer(&framebuffer_info, None) } {
        Ok(framebuffer) => Ok((image_view, framebuffer)),
        Err(error) => {
            // SAFETY: the view was created here and nothing uses it.
            unsafe { device.destroy_image_view(image_view, None) };
            Err(RendererError::from(error))
        }
    }
}

/// Destroys one imported slot's Vulkan objects. The host object behind the
/// image — an IOSurface or an NT handle — is not touched.
fn destroy_imported(device: &ash::Device, imported: ImportedSlot) {
    // SAFETY: the caller guarantees no submission references them; the image
    // memory is Vulkan-owned even when the pixels are the host's.
    unsafe {
        device.destroy_framebuffer(imported.framebuffer, None);
        device.destroy_image_view(imported.image_view, None);
        device.destroy_image(imported.image, None);
        device.free_memory(imported.memory, None);
    }
}

/// The `vk::Extent3D` of one target extent.
fn extent_of(size: PhysicalSize) -> vk::Extent3D {
    vk::Extent3D {
        width: size.width,
        height: size.height,
        depth: 1,
    }
}
