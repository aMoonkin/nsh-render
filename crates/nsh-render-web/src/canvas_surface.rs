//! The WebGPU `<canvas>` surface one viewport presents through.
//!
//! A stage 2 GPU source renders directly into a browser canvas: the runtime
//! resolves the host's opaque surface id to the element, creates a
//! `wgpu::Surface` over it from the domain's shared `Instance`, and
//! configures it for the domain's shared `Device`. Presentation is then a
//! swap-chain hand-off — `get_current_texture`, render, `present` — with no
//! readback, no PNG and no `Blob` URL.
//!
//! The surface is single-sampled; 4× MSAA renders into a cached multisampled
//! attachment and resolves into the swap-chain texture, exactly as the native
//! host-owned targets do.

use nsh_render_core::{
    AlphaMode, EventSink, PhysicalSize, RenderError, RenderEvent,
    protocol::{CaptureCommand, capture_ready_json, events},
};
use wgpu::{CompositeAlphaMode, TextureFormat, TextureUsages, TextureView, TextureViewDescriptor};

use crate::png::png_bytes_with_alpha;
use crate::targets::canvas_for_surface;

/// The canvas render pass's sample count.
pub(crate) const SAMPLE_COUNT: u32 = 4;

/// One viewport's configured surface and its multisampled attachment.
pub(crate) struct CanvasSurface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    format: TextureFormat,
    size: PhysicalSize,
    /// The alpha mode the surface was configured for; captures encode the
    /// copied texels with it.
    alpha: AlphaMode,
    /// The multisampled colour attachment and the view the pass renders
    /// into; `None` when the browser grants no multisampling.
    msaa: Option<(wgpu::Texture, TextureView)>,
}

/// One acquired swap-chain frame, with the attachment views a render pass
/// needs.
pub(crate) struct SurfaceFrame {
    /// The swap-chain texture; call [`wgpu::SurfaceTexture::present`] after
    /// the frame's work is submitted.
    pub(crate) texture: wgpu::SurfaceTexture,
    /// The view the colour pass renders into: the multisampled attachment
    /// when one exists, else the swap-chain view.
    pub(crate) attachment: TextureView,
    /// The swap-chain view a multisampled pass resolves into.
    pub(crate) resolve: Option<TextureView>,
}

impl CanvasSurface {
    /// Creates and configures the surface over the host's canvas.
    pub(crate) fn new(
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        surface_id: u64,
        size: PhysicalSize,
        alpha: AlphaMode,
    ) -> Result<Self, RenderError> {
        let canvas = canvas_for_surface(surface_id).ok_or_else(|| {
            RenderError::invalid("the host canvas is no longer registered for this viewport")
        })?;
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas))
            .map_err(|error| {
                RenderError::unavailable(format!("cannot create a WebGPU canvas surface: {error}"))
            })?;
        let capabilities = surface.get_capabilities(adapter);
        let format = select_format(&capabilities).ok_or_else(|| {
            RenderError::unavailable("the WebGPU canvas grants no non-sRGB presentation format")
        })?;
        let alpha_mode = select_alpha(&capabilities.alpha_modes, alpha);
        let usage = TextureUsages::RENDER_ATTACHMENT
            | if capabilities.usages.contains(TextureUsages::COPY_SRC) {
                // Capture copies the swap-chain texture before presenting.
                TextureUsages::COPY_SRC
            } else {
                TextureUsages::empty()
            };
        let config = wgpu::SurfaceConfiguration {
            usage,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface.configure(device, &config);
        let msaa = multisample_target(device, &config);
        Ok(Self {
            surface,
            config,
            format,
            size,
            alpha,
            msaa,
        })
    }

    /// The granted surface format.
    pub(crate) fn format(&self) -> TextureFormat {
        self.format
    }

    /// The alpha mode the surface was configured for.
    pub(crate) fn alpha(&self) -> AlphaMode {
        self.alpha
    }

    /// The render pass's sample count.
    pub(crate) fn sample_count(&self) -> u32 {
        if self.msaa.is_some() { SAMPLE_COUNT } else { 1 }
    }

    /// Whether a capture may copy the swap-chain texture.
    pub(crate) fn copy_source(&self) -> bool {
        self.config.usage.contains(TextureUsages::COPY_SRC)
    }

    /// Reconfigures the surface and rebuilds the attachment at `size`.
    pub(crate) fn resize(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        if size.is_empty() || size == self.size {
            return;
        }
        self.size = size;
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(device, &self.config);
        self.msaa = multisample_target(device, &self.config);
    }

    /// Acquires the next swap-chain frame, reconfiguring once when the
    /// browser reports the surface outdated or lost.
    ///
    /// `None` means the frame should be skipped: a timeout, an occluded
    /// canvas, a validation failure or a second loss all leave the source
    /// free to retry on a later tick without dropping a frame permanently.
    pub(crate) fn acquire(&mut self, device: &wgpu::Device) -> Option<SurfaceFrame> {
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(device, &self.config);
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(texture)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let view = texture
            .texture
            .create_view(&TextureViewDescriptor::default());
        Some(match &self.msaa {
            Some((_, attachment)) => SurfaceFrame {
                texture,
                attachment: attachment.clone(),
                resolve: Some(view),
            },
            None => SurfaceFrame {
                texture,
                attachment: view,
                resolve: None,
            },
        })
    }
}

/// The first non-sRGB presentation format the surface grants.
///
/// The scene's renderer writes linear values without a gamma conversion, as
/// the native zero-copy targets do; an sRGB swap-chain format would apply one
/// and wash the cube out, so the plain `Rgba8Unorm`/`Bgra8Unorm` pair is
/// preferred and an sRGB format is the last resort.
fn select_format(capabilities: &wgpu::SurfaceCapabilities) -> Option<TextureFormat> {
    for format in [TextureFormat::Rgba8Unorm, TextureFormat::Bgra8Unorm] {
        if capabilities.formats.contains(&format) {
            return Some(format);
        }
    }
    capabilities
        .formats
        .iter()
        .copied()
        .find(|format| !is_srgb(*format))
}

/// Whether `format` is an sRGB swap-chain format.
fn is_srgb(format: TextureFormat) -> bool {
    matches!(
        format,
        TextureFormat::Rgba8UnormSrgb | TextureFormat::Bgra8UnormSrgb
    )
}

/// The composite alpha mode the granted list supports for `alpha`.
fn select_alpha(modes: &[CompositeAlphaMode], alpha: AlphaMode) -> CompositeAlphaMode {
    let preferred = match alpha {
        AlphaMode::Premultiplied => CompositeAlphaMode::PreMultiplied,
        _ => CompositeAlphaMode::Opaque,
    };
    if modes.contains(&preferred) {
        preferred
    } else if modes.contains(&CompositeAlphaMode::Auto) {
        CompositeAlphaMode::Auto
    } else {
        modes.first().copied().unwrap_or(CompositeAlphaMode::Auto)
    }
}

/// The multisampled colour attachment a resolve pass renders into.
fn multisample_target(
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
) -> Option<(wgpu::Texture, TextureView)> {
    if SAMPLE_COUNT <= 1 {
        return None;
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nsh-render web canvas msaa"),
        size: wgpu::Extent3d {
            width: config.width.max(1),
            height: config.height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: SAMPLE_COUNT,
        dimension: wgpu::TextureDimension::D2,
        format: config.format,
        usage: TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor::default());
    Some((texture, view))
}

/// One capture copy in flight: the swap-chain texture's staging buffer, its
/// layout and the requests it answers once the mapping arrives.
pub(crate) struct PendingCapture {
    buffer: wgpu::Buffer,
    size: PhysicalSize,
    padded_bytes_per_row: u32,
    bgra: bool,
    /// The surface's alpha mode; the PNG encoder interprets the copied
    /// texels with it.
    alpha: AlphaMode,
    commands: Vec<CaptureCommand>,
    events: EventSink,
}

/// Records one `commands::CAPTURE` copy of the swap-chain texture into a
/// one-shot staging buffer. The caller submits and then calls [`arm_capture`];
/// no normal frame records this.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_capture_copy(
    encoder: &mut wgpu::CommandEncoder,
    device: &wgpu::Device,
    texture: &wgpu::Texture,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
    alpha: AlphaMode,
    commands: Vec<CaptureCommand>,
    events: EventSink,
) -> PendingCapture {
    let padded_bytes_per_row =
        (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nsh-render web capture"),
        size: u64::from(padded_bytes_per_row) * u64::from(size.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row),
                rows_per_image: Some(size.height),
            },
        },
        wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
    );
    PendingCapture {
        buffer,
        size,
        padded_bytes_per_row,
        bgra: matches!(
            format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        ),
        alpha,
        commands,
        events,
    }
}

/// Arms the capture's `mapAsync` callback, which turns the copied swap-chain
/// texture into a PNG and answers every queued request.
pub(crate) fn arm_capture(capture: PendingCapture) {
    let PendingCapture {
        buffer,
        size,
        padded_bytes_per_row,
        bgra,
        alpha,
        commands,
        events,
    } = capture;
    let mapped = buffer.clone();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            if result.is_err() {
                return;
            }
            let tight = size.width as usize * 4;
            let mut rgba = vec![0_u8; tight * size.height as usize];
            {
                let data = mapped.slice(..).get_mapped_range();
                for (row, out) in rgba.chunks_exact_mut(tight).enumerate() {
                    let start = row * padded_bytes_per_row as usize;
                    out.copy_from_slice(&data[start..start + tight]);
                }
            }
            mapped.unmap();
            if bgra {
                for pixel in rgba.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
            match png_bytes_with_alpha(size.width, size.height, &rgba, alpha) {
                Ok(png) => {
                    for command in commands {
                        (events)(RenderEvent::Business {
                            name: events::CAPTURE_READY.into(),
                            data: capture_ready_json(
                                command.request_id,
                                size.width,
                                size.height,
                                None,
                                Some(&png),
                            ),
                        });
                    }
                }
                Err(error) => (events)(RenderEvent::Error(error)),
            }
        });
}
