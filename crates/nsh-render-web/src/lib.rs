//! Offscreen wgpu rendering on WebGPU for NSH's web runtime: one call renders
//! one frame into an offscreen RGBA8 target, then an asynchronous map reads
//! it back and a PNG `data:` URL carries it to `<Canvas>.drawImage`. There
//! are no threads and no render worker: WebAssembly has neither here, and
//! the engine's tasks drive the readback future.
//!
//! `WebRenderHost::render_scene` draws the backend-neutral scene vocabulary
//! with the same `nsh_render_scene_wgpu::SceneRenderer` the native backend
//! uses; `WebRenderHost::start_frame` stays the raw escape hatch for a
//! caller that records its own passes. The renderer is created once per
//! host and rebuilt only when the host is replaced.
//!
//! Empty off WebAssembly, like NSH's other platform crates off their targets.

#![cfg(target_arch = "wasm32")]

use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use nsh_render_core::{PhysicalSize, RenderError, protocol::codes};
use nsh_render_scene as scene;
use nsh_render_scene::Frame as SceneFrame;
use nsh_render_scene_wgpu::SceneRenderer;

/// The offscreen target's format: RGBA8 bytes, exactly what `RenderFrame`
/// and the PNG encoder carry. Browsers display the PNG as sRGB, as the
/// macOS path's sRGB-tagged presentation shows its frames.
pub const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A WebGPU device rendering offscreen frames and reading them back.
pub struct WebRenderHost {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::AdapterInfo,
    target: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    readback: Option<(wgpu::Buffer, u32)>,
    /// The neutral scene renderer, created with the first scene frame and
    /// kept for the host's lifetime (it owns the pipelines and mesh cache).
    scene_renderer: Option<SceneRenderer>,
}

impl WebRenderHost {
    /// Requests the browser's WebGPU adapter and device. Resolves with an
    /// `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` error where WebGPU is missing
    /// or only a software adapter answers.
    pub async fn request() -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::BROWSER_WEBGPU,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .map_err(|error| RenderError::unavailable(format!("no WebGPU adapter: {error}")))?;
        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            return Err(RenderError::unavailable(
                "only a software WebGPU adapter is available",
            ));
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("nsh-render web device"),
                ..Default::default()
            })
            .await
            .map_err(|error| {
                RenderError::unavailable(format!("cannot create a WebGPU device: {error}"))
            })?;
        Ok(Self {
            device,
            queue,
            adapter: info,
            target: None,
            readback: None,
            scene_renderer: None,
        })
    }

    /// The device frames are recorded with.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// The queue frames are submitted to.
    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// The adapter's backend (`wgpu::Backend::BrowserWebGpu`).
    pub fn backend(&self) -> wgpu::Backend {
        self.adapter.backend
    }

    /// The adapter's name, for diagnostics.
    pub fn adapter_name(&self) -> &str {
        &self.adapter.name
    }

    /// The format of the color target `record` draws into.
    pub fn target_format(&self) -> wgpu::TextureFormat {
        TARGET_FORMAT
    }

    /// Records and submits one frame of `size` with `record` and starts its
    /// asynchronous readback. The returned future resolves to tightly packed
    /// RGBA8 pixels; until it resolves the caller must not start another
    /// frame (the readback buffer is shared).
    pub fn start_frame(
        &mut self,
        size: PhysicalSize,
        record: impl FnOnce(
            &wgpu::Device,
            &wgpu::Queue,
            &wgpu::TextureView,
            &mut wgpu::CommandEncoder,
        ) -> Result<(), RenderError>,
    ) -> Result<PendingFrame, RenderError> {
        if size.is_empty() {
            return Err(RenderError::invalid("cannot render an empty frame"));
        }
        self.ensure_target(size);
        let (texture, view, _) = self.target.as_ref().unwrap();
        let (buffer, padded_bytes_per_row) = self.readback.as_ref().unwrap();
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nsh-render web frame"),
            });
        record(&self.device, &self.queue, view, &mut encoder)?;
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(*padded_bytes_per_row),
                    rows_per_image: Some(size.height),
                },
            },
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        Ok(PendingFrame::map(
            buffer.clone(),
            size,
            *padded_bytes_per_row,
        ))
    }

    /// Asks `scene` for one frame of `size` and records it with the neutral
    /// scene vocabulary, then starts the frame's asynchronous readback.
    ///
    /// This is the shared implementation the native worker also drives: the
    /// same [`SceneRenderer`] draws meshes, lines, the camera and the clear
    /// color. The view is reported at a scale factor of 1: the web pointer
    /// protocol carries deltas, not absolute positions, so the demo's
    /// selection stays a host-side placeholder on this path.
    pub fn render_scene(
        &mut self,
        size: PhysicalSize,
        scene: &mut impl scene::Scene,
    ) -> Result<PendingFrame, RenderError> {
        let view = scene::View::new(size, 1.0);
        let mut frame = SceneFrame::new();
        scene.frame(&view, &mut frame)?;
        let mut renderer = self
            .scene_renderer
            .take()
            .unwrap_or_else(|| SceneRenderer::new(&self.device, TARGET_FORMAT));
        let pending = self.start_frame(size, |device, queue, view, encoder| {
            renderer.render(device, queue, encoder, view, size, &frame);
            Ok(())
        });
        self.scene_renderer = Some(renderer);
        pending
    }

    /// Recreates the color target and readback buffer when the size changed.
    fn ensure_target(&mut self, size: PhysicalSize) {
        if self.target.as_ref().is_some_and(|(_, _, old)| *old == size) {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nsh-render web target"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let padded_bytes_per_row =
            (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nsh-render web readback"),
            size: u64::from(padded_bytes_per_row) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.target = Some((texture, view, size));
        self.readback = Some((buffer, padded_bytes_per_row));
    }
}

struct MapState {
    result: Option<Result<(), String>>,
    waker: Option<Waker>,
}

/// A frame's asynchronous readback (`WebRenderHost::start_frame`): resolves
/// to the frame's tightly packed RGBA8 pixels once the browser reports the
/// mapping.
pub struct PendingFrame {
    buffer: wgpu::Buffer,
    size: PhysicalSize,
    padded_bytes_per_row: u32,
    state: Rc<RefCell<MapState>>,
}

impl PendingFrame {
    fn map(buffer: wgpu::Buffer, size: PhysicalSize, padded_bytes_per_row: u32) -> Self {
        let state = Rc::new(RefCell::new(MapState {
            result: None,
            waker: None,
        }));
        let woken = Rc::clone(&state);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let mut state = woken.borrow_mut();
                state.result = Some(result.map_err(|error| error.to_string()));
                if let Some(waker) = state.waker.take() {
                    waker.wake();
                }
            });
        Self {
            buffer,
            size,
            padded_bytes_per_row,
            state,
        }
    }
}

impl Future for PendingFrame {
    type Output = Result<Vec<u8>, RenderError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.state.borrow_mut();
        let Some(result) = state.result.take() else {
            state.waker = Some(cx.waker().clone());
            return Poll::Pending;
        };
        drop(state);
        if let Err(error) = result {
            self.buffer.unmap();
            return Poll::Ready(Err(RenderError::new(
                codes::DEVICE_LOST,
                format!("frame readback failed: {error}"),
            )));
        }
        let tight = (self.size.width * 4) as usize;
        let mut pixels = vec![0_u8; tight * self.size.height as usize];
        {
            let mapped = self.buffer.slice(..).get_mapped_range();
            for (row, target) in pixels.chunks_exact_mut(tight).enumerate() {
                let start = row * self.padded_bytes_per_row as usize;
                target.copy_from_slice(&mapped[start..start + tight]);
            }
        }
        self.buffer.unmap();
        Poll::Ready(Ok(pixels))
    }
}

/// Encodes tightly packed RGBA8 pixels as a `data:image/png;base64,` URL.
pub fn png_data_url(width: u32, height: u32, rgba: &[u8]) -> Result<String, RenderError> {
    let expected = (width * height * 4) as usize;
    if rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|error| RenderError::invalid(format!("cannot encode the frame: {error}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|error| RenderError::invalid(format!("cannot encode the frame: {error}")))?;
    }
    Ok(nsh_core::platform::clipboard::data_uri(
        "image/png",
        &encoded,
    ))
}
