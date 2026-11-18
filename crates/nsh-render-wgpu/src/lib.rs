//! A complete asynchronous wgpu scene worker for `nsh-render`.
//!
//! Device creation, updates, command recording, submission and asynchronous
//! readback all happen off the platform UI thread. The first presenter format
//! is tightly packed RGBA8; native shared-texture presenters can build on the
//! same scene trait without changing application code.

use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nsh_render::{PhysicalSize, RenderError, RenderFrame, RenderStats, SceneUpdate, UpdateQueue};
use serde_json::Value as JsonValue;

pub use wgpu;

/// A message emitted by a scene or the render host.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RenderEvent {
    /// An application-defined event.
    Business {
        /// The event name.
        name: Arc<str>,
        /// Its data payload.
        data: JsonValue,
    },
    /// A host or scene error.
    Error(RenderError),
    /// Counters after a submitted or displayed frame.
    Stats(RenderStats),
}

/// A thread-safe destination for completed frames.
pub type FrameSink = Arc<dyn Fn(RenderFrame) + Send + Sync + 'static>;
/// A thread-safe destination for render events.
pub type EventSink = Arc<dyn Fn(RenderEvent) + Send + Sync + 'static>;

/// Configuration shared by a registered scene factory.
#[derive(Debug, Clone)]
pub struct WgpuOptions {
    /// Requested adapter power preference.
    pub power_preference: wgpu::PowerPreference,
    /// Required wgpu features.
    pub required_features: wgpu::Features,
    /// Required wgpu limits.
    pub required_limits: wgpu::Limits,
    /// Allow a CPU adapter.
    pub allow_software_adapter: bool,
    /// Maximum target allocation dimension. This is a quota, not a shader cap.
    pub max_side: u32,
    /// Maximum ordered updates waiting in the worker channel.
    pub update_capacity: usize,
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            power_preference: wgpu::PowerPreference::HighPerformance,
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            allow_software_adapter: false,
            max_side: 8192,
            update_capacity: 4096,
        }
    }
}

/// The shared wgpu context supplied to a scene.
#[derive(Clone)]
pub struct WgpuContext {
    /// The device shared by compatible render views.
    pub device: Arc<wgpu::Device>,
    /// Its queue.
    pub queue: Arc<wgpu::Queue>,
    /// The current context generation.
    pub generation: u64,
    event_sink: EventSink,
}

impl WgpuContext {
    /// Emits an application event to the platform adapter.
    pub fn emit(&self, name: impl Into<Arc<str>>, data: JsonValue) {
        (self.event_sink)(RenderEvent::Business {
            name: name.into(),
            data,
        });
    }
}

/// A host-owned final color target and its one submission encoder.
pub struct WgpuTarget<'a> {
    /// The final color texture view. It must not be retained by the scene.
    pub view: &'a wgpu::TextureView,
    /// The encoder to which all passes for this frame are recorded.
    pub encoder: &'a mut wgpu::CommandEncoder,
    /// The target's physical size.
    pub size: PhysicalSize,
    /// The target format.
    pub format: wgpu::TextureFormat,
    /// This frame's serial.
    pub serial: u64,
    /// The render clock's timestamp.
    pub now: Instant,
}

/// Application business logic rendered by the default wgpu host.
pub trait WgpuScene: Send + 'static {
    /// Creates pipelines and persistent GPU resources on the render worker.
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError>;

    /// Applies ordered business updates before the next frame.
    fn update(&mut self, _cx: &WgpuContext, _update: SceneUpdate) -> Result<(), RenderError> {
        Ok(())
    }

    /// Records compute and render passes for one complete output target.
    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError>;

    /// Releases resources for the current generation.
    fn teardown(&mut self) {}
}

/// A running scene. Methods are cheap, non-blocking channel operations.
#[derive(Clone)]
pub struct WgpuHandle {
    tx: Sender<Message>,
    event_sink: EventSink,
}

impl WgpuHandle {
    /// Queues a business update.
    pub fn update(&self, update: SceneUpdate) {
        self.send(Message::Update(update));
    }

    /// Changes the physical target size.
    pub fn resize(&self, size: PhysicalSize) {
        self.send(Message::Resize(size));
    }

    /// Enables or disables display-clock-independent continuous rendering.
    ///
    /// Platform adapters can additionally gate this with native visibility.
    pub fn set_continuous(&self, continuous: bool) {
        self.send(Message::Continuous(continuous));
    }

    /// Requests worker shutdown without joining it on the caller's thread.
    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Message::Shutdown);
    }

    fn send(&self, message: Message) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(message) {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                "ERR_NSH_QUOTA_EXCEEDED",
                "the render worker channel is full",
            )));
        }
    }
}

/// Starts one scene on a worker thread.
pub fn spawn<S: WgpuScene>(
    scene: S,
    options: WgpuOptions,
    frame_sink: FrameSink,
    event_sink: EventSink,
) -> WgpuHandle {
    let (tx, rx) = crossbeam_channel::bounded(options.update_capacity.max(1));
    let worker_events = event_sink.clone();
    thread::Builder::new()
        .name("nsh-render-wgpu".to_owned())
        .spawn(move || run(scene, options, rx, frame_sink, worker_events))
        .expect("create the wgpu render worker");
    WgpuHandle { tx, event_sink }
}

#[derive(Debug)]
enum Message {
    Update(SceneUpdate),
    Resize(PhysicalSize),
    Continuous(bool),
    Shutdown,
}

struct TargetSlot {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    buffer: wgpu::Buffer,
    padded_bytes_per_row: u32,
    size: PhysicalSize,
    in_flight: bool,
}

fn targets(device: &wgpu::Device, size: PhysicalSize) -> Vec<TargetSlot> {
    (0..3)
        .map(|index| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nsh-render target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let padded_bytes_per_row =
                (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nsh-render readback"),
                size: u64::from(padded_bytes_per_row) * u64::from(size.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let _ = index;
            TargetSlot {
                _texture: texture,
                view,
                buffer,
                padded_bytes_per_row,
                size,
                in_flight: false,
            }
        })
        .collect()
}

fn run<S: WgpuScene>(
    mut scene: S,
    options: WgpuOptions,
    rx: Receiver<Message>,
    frame_sink: FrameSink,
    event_sink: EventSink,
) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: options.power_preference,
        ..Default::default()
    })) {
        Ok(adapter) => adapter,
        Err(error) => {
            (event_sink)(RenderEvent::Error(RenderError::unavailable(format!(
                "no wgpu adapter: {error}"
            ))));
            return;
        }
    };
    if !options.allow_software_adapter && adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        (event_sink)(RenderEvent::Error(RenderError::unavailable(
            "only a software wgpu adapter is available",
        )));
        return;
    }
    let required_limits = options
        .required_limits
        .clone()
        .using_resolution(adapter.limits());
    let (device, queue) =
        match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("nsh-render"),
            required_features: options.required_features,
            required_limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        })) {
            Ok(device) => device,
            Err(error) => {
                (event_sink)(RenderEvent::Error(RenderError::unavailable(format!(
                    "cannot create a wgpu device: {error}"
                ))));
                return;
            }
        };
    let cx = WgpuContext {
        device: Arc::new(device),
        queue: Arc::new(queue),
        generation: 1,
        event_sink: event_sink.clone(),
    };
    if let Err(error) = scene.setup(&cx) {
        (event_sink)(RenderEvent::Error(error));
        return;
    }

    let mut size = PhysicalSize::new(1, 1);
    let mut slots = targets(&cx.device, size);
    let mut updates = UpdateQueue::new(options.update_capacity.max(1));
    let mut continuous = false;
    let mut dirty = true;
    let mut serial = 0_u64;
    let mut stats = RenderStats::default();
    let (mapped_tx, mapped_rx) = crossbeam_channel::unbounded::<(usize, u64, Result<(), String>)>();
    let mut running = true;

    while running {
        collect_mapped(
            &cx,
            &mapped_rx,
            &mut slots,
            &frame_sink,
            &event_sink,
            &mut stats,
        );
        let in_flight = slots.iter().any(|slot| slot.in_flight);
        let message = if continuous {
            rx.recv_timeout(Duration::from_millis(16))
        } else if in_flight {
            rx.recv_timeout(Duration::from_millis(4))
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match message {
            Ok(message) => apply_message(
                message,
                &mut updates,
                &mut size,
                &mut continuous,
                &mut dirty,
                &mut running,
                &event_sink,
                &mut stats,
            ),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if !running {
            break;
        }
        while let Ok(message) = rx.try_recv() {
            apply_message(
                message,
                &mut updates,
                &mut size,
                &mut continuous,
                &mut dirty,
                &mut running,
                &event_sink,
                &mut stats,
            );
            if !running {
                break;
            }
        }
        if !running {
            break;
        }
        for update in updates.drain() {
            if let Err(error) = scene.update(&cx, update) {
                (event_sink)(RenderEvent::Error(error));
            }
        }

        if size.width > options.max_side || size.height > options.max_side {
            (event_sink)(RenderEvent::Error(RenderError::new(
                "ERR_NSH_QUOTA_EXCEEDED",
                format!(
                    "render target {}x{} exceeds the configured quota",
                    size.width, size.height
                ),
            )));
            dirty = false;
            continue;
        }
        if !size.is_empty()
            && slots.first().is_some_and(|slot| slot.size != size)
            && slots.iter().all(|slot| !slot.in_flight)
        {
            slots = targets(&cx.device, size);
            dirty = true;
        }

        if (dirty || continuous) && !size.is_empty() {
            if let Some((index, slot)) = slots
                .iter_mut()
                .enumerate()
                .find(|(_, slot)| !slot.in_flight)
            {
                serial += 1;
                let mut encoder =
                    cx.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("nsh-render frame"),
                        });
                let mut target = WgpuTarget {
                    view: &slot.view,
                    encoder: &mut encoder,
                    size,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    serial,
                    now: Instant::now(),
                };
                if let Err(error) = scene.render(&cx, &mut target) {
                    (event_sink)(RenderEvent::Error(error));
                    dirty = false;
                    continue;
                }
                encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &slot._texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &slot.buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(slot.padded_bytes_per_row),
                            rows_per_image: Some(size.height),
                        },
                    },
                    wgpu::Extent3d {
                        width: size.width,
                        height: size.height,
                        depth_or_array_layers: 1,
                    },
                );
                cx.queue.submit([encoder.finish()]);
                slot.in_flight = true;
                stats.submitted += 1;
                dirty = false;
                let mapped = mapped_tx.clone();
                slot.buffer
                    .slice(..)
                    .map_async(wgpu::MapMode::Read, move |result| {
                        let _ =
                            mapped.send((index, serial, result.map_err(|error| error.to_string())));
                    });
                (event_sink)(RenderEvent::Stats(stats));
            } else {
                stats.dropped += 1;
                dirty = true;
            }
        }
        let _ = cx.device.poll(wgpu::PollType::Poll);
    }
    scene.teardown();
}

#[allow(clippy::too_many_arguments)]
fn apply_message(
    message: Message,
    updates: &mut UpdateQueue,
    size: &mut PhysicalSize,
    continuous: &mut bool,
    dirty: &mut bool,
    running: &mut bool,
    event_sink: &EventSink,
    stats: &mut RenderStats,
) {
    match message {
        Message::Update(update) => {
            if *dirty {
                stats.coalesced += 1;
            }
            if let Err(error) = updates.push(update) {
                (event_sink)(RenderEvent::Error(error));
            }
            *dirty = true;
        }
        Message::Resize(next) => {
            if *size != next {
                if *dirty {
                    stats.coalesced += 1;
                }
                *size = next;
                *dirty = true;
            }
        }
        Message::Continuous(next) => {
            *continuous = next;
            *dirty = true;
        }
        Message::Shutdown => *running = false,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_mapped(
    cx: &WgpuContext,
    mapped_rx: &Receiver<(usize, u64, Result<(), String>)>,
    slots: &mut [TargetSlot],
    frame_sink: &FrameSink,
    event_sink: &EventSink,
    stats: &mut RenderStats,
) {
    while let Ok((index, serial, result)) = mapped_rx.try_recv() {
        let Some(slot) = slots.get_mut(index) else {
            continue;
        };
        slot.in_flight = false;
        match result {
            Ok(()) => {
                let mapped = slot.buffer.slice(..).get_mapped_range();
                let frame_size = slot.size;
                let mut pixels = vec![0_u8; (frame_size.width * frame_size.height * 4) as usize];
                let tight = (frame_size.width * 4) as usize;
                for (row, target) in pixels.chunks_exact_mut(tight).enumerate() {
                    let start = row * slot.padded_bytes_per_row as usize;
                    target.copy_from_slice(&mapped[start..start + tight]);
                }
                drop(mapped);
                slot.buffer.unmap();
                frame_sink(RenderFrame {
                    pixels,
                    size: frame_size,
                    serial,
                    generation: cx.generation,
                });
                stats.displayed += 1;
                (event_sink)(RenderEvent::Stats(*stats));
            }
            Err(error) => {
                slot.buffer.unmap();
                (event_sink)(RenderEvent::Error(RenderError::new(
                    "ERR_NSH_RENDER_DEVICE_LOST",
                    format!("readback failed: {error}"),
                )));
            }
        }
    }
}
