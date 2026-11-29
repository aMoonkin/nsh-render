//! The Vulkan renderer the demo brings: one rotating triangle drawn into an
//! offscreen image and copied back to CPU memory.
//!
//! This is the renderer an application already owns, reduced to the smallest
//! thing that still exercises a real device: its own instance and logical
//! device, its own target, its own command buffer and fence, and a readback
//! at the end. `ash` loads the Vulkan loader at run time, so the crate links
//! no Vulkan and builds where none is installed.
//!
//! `VK_KHR_portability_enumeration` and the enumeration flag are both
//! required on macOS: MoltenVK is a portability implementation, and without
//! them `vkCreateInstance` answers `ERROR_INCOMPATIBLE_DRIVER`.

use std::fmt;

use ash::vk;
use nsh_render::PhysicalSize;

/// SPIR-V for the two stages, compiled from the GLSL beside them
/// (`--target-env vulkan1.2`). Committed so the crate needs no shader
/// compiler to build.
const VERTEX_SPIRV: &[u8] = include_bytes!("../shaders/triangle.vert.spv");
const FRAGMENT_SPIRV: &[u8] = include_bytes!("../shaders/triangle.frag.spv");

/// The clear colour the test uses to tell the triangle from the background.
const CLEAR_COLOR: [f32; 4] = [0.04, 0.05, 0.09, 1.0];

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

/// One offscreen colour image with its framebuffer, readback buffer and
/// command buffer: the per-size half of the renderer.
struct Target {
    size: PhysicalSize,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    image_view: vk::ImageView,
    framebuffer: vk::Framebuffer,
    readback: vk::Buffer,
    readback_memory: vk::DeviceMemory,
    command: vk::CommandBuffer,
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
    command_pool: vk::CommandPool,
    render_pass: vk::RenderPass,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    vertex_buffer: vk::Buffer,
    vertex_memory: vk::DeviceMemory,
    fence: vk::Fence,
    format: vk::Format,
    target: Target,
}

impl VulkanRenderer {
    /// Brings up an instance, a device and a target of `size`.
    ///
    /// A zero-sized target has no image; the caller creates the renderer
    /// when the view first reports a non-empty size.
    pub fn new(size: PhysicalSize) -> Result<Self, RendererError> {
        if size.is_empty() {
            return Err(RendererError("a zero-sized target has no image".to_owned()));
        }

        // SAFETY: as in `vulkan_available`; the entry is kept in the
        // returned value and outlives the instance and device.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| RendererError(format!("no Vulkan loader: {error}")))?;
        let instance = create_instance(&entry)?;

        // SAFETY: `instance` is live and owns every physical device listed.
        let physical_device = unsafe { instance.enumerate_physical_devices() }
            .map_err(RendererError::from)?
            .into_iter()
            .find(|device| graphics_format(&instance, *device).is_some())
            .ok_or_else(|| {
                RendererError("no Vulkan device with a colour-attachment target".to_owned())
            })?;
        let format = graphics_format(&instance, physical_device)
            .ok_or_else(|| RendererError("the device lost its target format".to_owned()))?;

        // SAFETY: the physical device was enumerated from this instance.
        let queue_family =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) }
                .iter()
                .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .map(|index| index as u32)
                .ok_or_else(|| RendererError("the device has no graphics queue".to_owned()))?;

        // SAFETY: `physical_device` came from this instance; the returned
        // extension list belongs to it.
        let device_extensions =
            unsafe { instance.enumerate_device_extension_properties(physical_device) }
                .map_err(RendererError::from)?;
        // MoltenVK advertises `VK_KHR_portability_subset`; the spec requires
        // enabling it when it is advertised, or device creation is invalid.
        let mut enabled_extensions: Vec<*const std::ffi::c_char> = Vec::new();
        if device_extensions.iter().any(|extension| {
            extension
                .extension_name_as_c_str()
                .is_ok_and(|name| name == ash::khr::portability_subset::NAME)
        }) {
            enabled_extensions.push(ash::khr::portability_subset::NAME.as_ptr());
        }

        let priorities = [1.0f32];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&priorities);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&queue_info))
            .enabled_extension_names(&enabled_extensions);
        // SAFETY: the create info names one queue family of the physical
        // device and extensions it advertises.
        let device = unsafe { instance.create_device(physical_device, &device_info, None) }
            .map_err(RendererError::from)?;
        // SAFETY: the device was just created with this queue family.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };

        let command_pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: the pool belongs to a queue family of this device.
        let command_pool = unsafe { device.create_command_pool(&command_pool_info, None) }
            .map_err(RendererError::from)?;

        let render_pass = create_render_pass(&device, format)?;
        let pipeline_layout = create_pipeline_layout(&device)?;
        let pipeline = create_pipeline(&device, render_pass, pipeline_layout)?;

        let (vertex_buffer, vertex_memory) = upload_vertices(&instance, physical_device, &device)?;
        let fence_info = vk::FenceCreateInfo::default();
        // SAFETY: the fence belongs to this device and starts unsignalled.
        let fence =
            unsafe { device.create_fence(&fence_info, None) }.map_err(RendererError::from)?;

        let target = Target::new(
            &instance,
            physical_device,
            &device,
            command_pool,
            render_pass,
            format,
            size,
        )?;

        Ok(Self {
            _entry: entry,
            instance,
            physical_device,
            device,
            queue,
            command_pool,
            render_pass,
            pipeline_layout,
            pipeline,
            vertex_buffer,
            vertex_memory,
            fence,
            format,
            target,
        })
    }

    /// The target's current physical size.
    pub fn size(&self) -> PhysicalSize {
        self.target.size
    }

    /// Rebuilds the target when the view reports a new size.
    pub fn resize(&mut self, size: PhysicalSize) -> Result<(), RendererError> {
        if size.is_empty() || size == self.target.size {
            return Ok(());
        }
        // Build the replacement before tearing the old one down, so a
        // failed allocation leaves this renderer with a valid target.
        let target = Target::new(
            &self.instance,
            self.physical_device,
            &self.device,
            self.command_pool,
            self.render_pass,
            self.format,
            size,
        )?;
        // SAFETY: every submit for the old target was waited on, so no
        // command buffer or image is in use.
        unsafe {
            let _ = self.device.device_wait_idle();
            destroy_target(&self.device, self.command_pool, &self.target);
        }
        self.target = target;
        Ok(())
    }

    /// Draws one triangle at `angle` and returns tightly packed RGBA8.
    pub fn render(&mut self, angle: f32) -> Result<Vec<u8>, RendererError> {
        self.record(angle)?;

        let command_buffers = [self.target.command];
        let submit = vk::SubmitInfo::default().command_buffers(&command_buffers);
        // SAFETY: the command buffer was recorded and is not in use; the
        // fence was reset after the previous wait.
        unsafe {
            self.device
                .queue_submit(self.queue, std::slice::from_ref(&submit), self.fence)
                .map_err(RendererError::from)?;
            self.device
                .wait_for_fences(&[self.fence], true, u64::MAX)
                .map_err(RendererError::from)?;
            self.device
                .reset_fences(&[self.fence])
                .map_err(RendererError::from)?;
        }

        self.read_pixels()
    }

    /// Records the frame into the current command buffer.
    fn record(&self, angle: f32) -> Result<(), RendererError> {
        let size = self.target.size;
        let (width, height) = (size.width, size.height);
        let command = self.target.command;

        // SAFETY: the command buffer is not recording; the pool was created
        // with `RESET_COMMAND_BUFFER` and the previous submission completed.
        unsafe {
            self.device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                .map_err(RendererError::from)?;
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device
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
        let render_pass = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(self.target.framebuffer)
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

        // SAFETY: the command buffer is recording, and every handle named
        // here belongs to this device and outlives the submission, which is
        // waited on before `render` returns.
        unsafe {
            self.device
                .cmd_begin_render_pass(command, &render_pass, vk::SubpassContents::INLINE);
            self.device
                .cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            self.device
                .cmd_set_viewport(command, 0, std::slice::from_ref(&viewport));
            self.device
                .cmd_set_scissor(command, 0, std::slice::from_ref(&render_area));
            self.device
                .cmd_bind_vertex_buffers(command, 0, &[self.vertex_buffer], &[0]);
            self.device.cmd_push_constants(
                command,
                self.pipeline_layout,
                vk::ShaderStageFlags::VERTEX,
                0,
                &push_constants,
            );
            self.device.cmd_draw(command, 3, 1, 0, 0);
            self.device.cmd_end_render_pass(command);

            // The render pass leaves the image in TRANSFER_SRC_OPTIMAL; this
            // copies it into the host-visible buffer.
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
                self.target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.target.readback,
                std::slice::from_ref(&region),
            );

            // Make the copy visible to the host read after the fence.
            let barrier = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(self.target.readback)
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
        Ok(())
    }

    /// Copies the image's pixels out of the readback buffer and returns
    /// them as RGBA8.
    fn read_pixels(&self) -> Result<Vec<u8>, RendererError> {
        let size = self.target.size;
        let bytes = size.width as usize * size.height as usize * 4;
        let mut pixels = vec![0u8; bytes];

        // SAFETY: the buffer is host-visible and coherent, the fence wait
        // completed before this call, and the mapping is unmapped before
        // the buffer is next used.
        unsafe {
            let pointer = self
                .device
                .map_memory(
                    self.target.readback_memory,
                    0,
                    bytes as u64,
                    vk::MemoryMapFlags::empty(),
                )
                .map_err(RendererError::from)?;
            std::ptr::copy_nonoverlapping(pointer.cast::<u8>(), pixels.as_mut_ptr(), bytes);
            self.device.unmap_memory(self.target.readback_memory);
        }

        rgba8_from(self.format, &mut pixels)?;
        Ok(pixels)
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
            destroy_target(&self.device, self.command_pool, &self.target);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_buffer(self.vertex_buffer, None);
            self.device.free_memory(self.vertex_memory, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl Target {
    /// Allocates the image, view, framebuffer, readback buffer and command
    /// buffer for one size.
    fn new(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: &ash::Device,
        command_pool: vk::CommandPool,
        render_pass: vk::RenderPass,
        format: vk::Format,
        size: PhysicalSize,
    ) -> Result<Self, RendererError> {
        let extent = vk::Extent3D {
            width: size.width,
            height: size.height,
            depth: 1,
        };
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
        let image_view =
            unsafe { device.create_image_view(&view_info, None) }.map_err(RendererError::from)?;

        let attachments = [image_view];
        let framebuffer_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&attachments)
            .width(size.width)
            .height(size.height)
            .layers(1);
        // SAFETY: the attachment matches the render pass's only attachment.
        let framebuffer = unsafe { device.create_framebuffer(&framebuffer_info, None) }
            .map_err(RendererError::from)?;

        let bytes = size.width as u64 * size.height as u64 * 4;
        let (readback, readback_memory) = create_buffer(
            instance,
            physical_device,
            device,
            bytes,
            vk::BufferUsageFlags::TRANSFER_DST,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;

        let command_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool belongs to this device and has room for one
        // primary buffer.
        let command = unsafe { device.allocate_command_buffers(&command_info) }
            .map_err(RendererError::from)?[0];

        Ok(Self {
            size,
            image,
            image_memory,
            image_view,
            framebuffer,
            readback,
            readback_memory,
            command,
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

/// Finds a memory type with `required` properties among `type_bits`.
fn find_memory_type(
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
    let memory_type = find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        properties,
    )?;
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: the requirements came from this buffer and the type was
    // picked from the device's own memory types.
    let memory =
        unsafe { device.allocate_memory(&allocate_info, None) }.map_err(RendererError::from)?;
    // SAFETY: the allocation satisfies the buffer's requirements.
    unsafe { device.bind_buffer_memory(buffer, memory, 0) }.map_err(RendererError::from)?;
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
    let memory_type = find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )?;
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: the requirements came from this image and the type was picked
    // from the device's own memory types.
    let memory =
        unsafe { device.allocate_memory(&allocate_info, None) }.map_err(RendererError::from)?;
    // SAFETY: the allocation satisfies the image's requirements.
    unsafe { device.bind_image_memory(image, memory, 0) }.map_err(RendererError::from)?;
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
    unsafe {
        let pointer = device
            .map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty())
            .map_err(RendererError::from)?;
        std::ptr::copy_nonoverlapping(
            TRIANGLE.as_ptr().cast::<u8>(),
            pointer.cast::<u8>(),
            bytes as usize,
        );
        device.unmap_memory(memory);
    }
    Ok((buffer, memory))
}

/// The single-attachment render pass: clear, draw, and leave the image
/// ready for the transfer.
fn create_render_pass(
    device: &ash::Device,
    format: vk::Format,
) -> Result<vk::RenderPass, RendererError> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
    let color_attachment = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_attachments = [color_attachment];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_attachments);
    let attachments = [attachment];
    let subpasses = [subpass];
    // Entering the render pass and leaving it to the transfer are the two
    // points where the layout changes; both need a dependency.
    let dependencies = [
        vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
        vk::SubpassDependency::default()
            .src_subpass(0)
            .dst_subpass(vk::SUBPASS_EXTERNAL)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
            .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
    ];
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
///
/// # Safety
///
/// `device` must own every handle in `target`, `command_pool` must be the
/// pool its command buffer came from, the queue must be idle, and the target
/// must not be used afterwards.
unsafe fn destroy_target(device: &ash::Device, command_pool: vk::CommandPool, target: &Target) {
    // SAFETY: the caller's contract covers every call here: the device owns
    // the handles, the pool owns the command buffer, and nothing is in use.
    unsafe {
        device.destroy_framebuffer(target.framebuffer, None);
        device.destroy_image_view(target.image_view, None);
        device.destroy_image(target.image, None);
        device.free_memory(target.image_memory, None);
        device.destroy_buffer(target.readback, None);
        device.free_memory(target.readback_memory, None);
        device.free_command_buffers(command_pool, &[target.command]);
    }
}
