//! Asynchronous wgpu scene workers and native/readback frame delivery.
//!
//! Device creation, updates, command recording, submission and readback happen
//! off the platform UI thread. On Apple platforms a Metal device renders into
//! IOSurfaces; no pixels are read back on that path. Other devices use RGBA8
//! readback frames.

use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nsh_render::{PhysicalSize, RenderError, RenderFrame, RenderStats, SceneUpdate, UpdateQueue};
use serde_json::Value as JsonValue;

mod domain;
#[cfg(target_vendor = "apple")]
mod surface;

pub use domain::{WgpuContext, WgpuDeviceDomain, WgpuOptions};
#[cfg(target_vendor = "apple")]
pub use objc2_io_surface::IOSurfaceRef;
pub use wgpu;

/// A retained IOSurface that can be handed to the main queue for display.
///
/// IOSurface is a thread-safe Core Foundation object. This wrapper moves only
/// retained references; it never maps or mutates the surface's pixel storage.
#[cfg(target_vendor = "apple")]
#[derive(Clone)]
pub struct SharedIOSurface(objc2_core_foundation::CFRetained<IOSurfaceRef>);

#[cfg(target_vendor = "apple")]
impl AsRef<IOSurfaceRef> for SharedIOSurface {
    fn as_ref(&self) -> &IOSurfaceRef {
        &self.0
    }
}

// SAFETY: IOSurface supports cross-thread retain/release and Core Animation
// accepts the same retained object on the main thread. Pixel access remains
// synchronized by the render-worker slot state and `IOSurfaceIsInUse`.
#[cfg(target_vendor = "apple")]
unsafe impl Send for SharedIOSurface {}
// SAFETY: shared references permit only borrowing the immutable CF reference.
#[cfg(target_vendor = "apple")]
unsafe impl Sync for SharedIOSurface {}

/// A completed frame, either CPU pixels or an Apple shared surface.
pub enum WgpuFrame {
    /// A complete frame copied out of the GPU.
    Readback(RenderFrame),
    /// A Metal-rendered IOSurface, retained until presentation returns.
    #[cfg(target_vendor = "apple")]
    Surface {
        /// The surface to set as the view layer's contents.
        surface: SharedIOSurface,
        /// The frame's physical size.
        size: PhysicalSize,
        /// The frame serial.
        serial: u64,
        /// The device generation.
        generation: u64,
    },
}

impl WgpuFrame {
    /// The frame serial regardless of its presentation representation.
    pub fn serial(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.serial,
            #[cfg(target_vendor = "apple")]
            Self::Surface { serial, .. } => *serial,
        }
    }
}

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
pub type FrameSink = Arc<dyn Fn(WgpuFrame) + Send + Sync + 'static>;
/// A thread-safe destination for render events.
pub type EventSink = Arc<dyn Fn(RenderEvent) + Send + Sync + 'static>;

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

    /// Enables or disables continuous rendering.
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

pub(crate) fn spawn<S: WgpuScene>(
    domain: WgpuDeviceDomain,
    scene: S,
    frame_sink: FrameSink,
    event_sink: EventSink,
) -> WgpuHandle {
    let (tx, rx) = crossbeam_channel::bounded(domain.options().update_capacity.max(1));
    let worker_events = event_sink.clone();
    thread::Builder::new()
        .name(format!("nsh-render-wgpu-{}", domain.id()))
        .spawn(move || run(scene, domain, rx, frame_sink, worker_events))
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

enum TargetBacking {
    Readback {
        buffer: wgpu::Buffer,
        padded_bytes_per_row: u32,
    },
    #[cfg(target_vendor = "apple")]
    Surface {
        surface: objc2_core_foundation::CFRetained<IOSurfaceRef>,
    },
}

struct TargetSlot {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: PhysicalSize,
    in_flight: bool,
    backing: TargetBacking,
}

fn readback_targets(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
) -> Vec<TargetSlot> {
    (0..3)
        .map(|_| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nsh-render readback target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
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
            TargetSlot {
                texture,
                view,
                size,
                in_flight: false,
                backing: TargetBacking::Readback {
                    buffer,
                    padded_bytes_per_row,
                },
            }
        })
        .collect()
}

fn targets(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
) -> Vec<TargetSlot> {
    #[cfg(target_vendor = "apple")]
    if format == wgpu::TextureFormat::Bgra8Unorm
        && let Some(slots) = surface::slots(device, size)
    {
        log::info!("render target presentation: IOSurface (BGRA8Unorm)");
        return slots;
    }
    log::info!("render target presentation: asynchronous CPU readback ({format:?})");
    readback_targets(device, size, format)
}

fn run<S: WgpuScene>(
    mut scene: S,
    domain: WgpuDeviceDomain,
    rx: Receiver<Message>,
    frame_sink: FrameSink,
    event_sink: EventSink,
) {
    let options = domain.options().clone();
    let cx = match domain.context(event_sink.clone()) {
        Ok(cx) => cx,
        Err(error) => {
            (event_sink)(RenderEvent::Error(error));
            return;
        }
    };
    if let Err(error) = scene.setup(&cx) {
        (event_sink)(RenderEvent::Error(error));
        return;
    }

    let mut size = PhysicalSize::new(1, 1);
    let mut slots = targets(&cx.device, size, cx.target_format());
    let mut shown = None;
    let mut updates = UpdateQueue::new(options.update_capacity.max(1));
    let mut continuous = false;
    let mut dirty = true;
    let mut serial = 0_u64;
    let mut stats = RenderStats::default();
    let (mapped_tx, mapped_rx) = crossbeam_channel::unbounded::<(usize, u64, Result<(), String>)>();
    let mut running = true;

    while running {
        collect_completed(
            &cx,
            &mapped_rx,
            &mut slots,
            &mut shown,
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
            slots = targets(&cx.device, size, cx.target_format());
            shown = None;
            dirty = true;
        }

        if (dirty || continuous) && !size.is_empty() {
            let free = slots.iter().enumerate().position(|(index, slot)| {
                if slot.in_flight {
                    return false;
                }
                match &slot.backing {
                    TargetBacking::Readback { .. } => true,
                    #[cfg(target_vendor = "apple")]
                    TargetBacking::Surface { surface } => {
                        shown != Some(index) && !surface.is_in_use()
                    }
                }
            });
            if let Some(index) = free {
                let slot = &mut slots[index];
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
                    format: cx.target_format(),
                    serial,
                    now: Instant::now(),
                };
                if let Err(error) = scene.render(&cx, &mut target) {
                    (event_sink)(RenderEvent::Error(error));
                    dirty = false;
                    continue;
                }
                if let TargetBacking::Readback {
                    buffer,
                    padded_bytes_per_row,
                } = &slot.backing
                {
                    encoder.copy_texture_to_buffer(
                        wgpu::TexelCopyTextureInfo {
                            texture: &slot.texture,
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
                }
                cx.queue.submit([encoder.finish()]);
                slot.in_flight = true;
                stats.submitted += 1;
                dirty = false;
                let mapped = mapped_tx.clone();
                match &slot.backing {
                    TargetBacking::Readback { buffer, .. } => {
                        buffer
                            .slice(..)
                            .map_async(wgpu::MapMode::Read, move |result| {
                                let _ = mapped.send((
                                    index,
                                    serial,
                                    result.map_err(|error| error.to_string()),
                                ));
                            });
                    }
                    #[cfg(target_vendor = "apple")]
                    TargetBacking::Surface { .. } => {
                        cx.queue.on_submitted_work_done(move || {
                            let _ = mapped.send((index, serial, Ok(())));
                        });
                    }
                }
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
fn collect_completed(
    cx: &WgpuContext,
    completed_rx: &Receiver<(usize, u64, Result<(), String>)>,
    slots: &mut [TargetSlot],
    shown: &mut Option<usize>,
    frame_sink: &FrameSink,
    event_sink: &EventSink,
    stats: &mut RenderStats,
) {
    while let Ok((index, serial, result)) = completed_rx.try_recv() {
        let Some(slot) = slots.get_mut(index) else {
            continue;
        };
        slot.in_flight = false;
        match result {
            Ok(()) => match &slot.backing {
                TargetBacking::Readback {
                    buffer,
                    padded_bytes_per_row,
                } => {
                    let mapped = buffer.slice(..).get_mapped_range();
                    let frame_size = slot.size;
                    let mut pixels =
                        vec![0_u8; (frame_size.width * frame_size.height * 4) as usize];
                    let tight = (frame_size.width * 4) as usize;
                    for (row, target) in pixels.chunks_exact_mut(tight).enumerate() {
                        let start = row * *padded_bytes_per_row as usize;
                        target.copy_from_slice(&mapped[start..start + tight]);
                    }
                    drop(mapped);
                    buffer.unmap();
                    if cx.target_format() == wgpu::TextureFormat::Bgra8Unorm {
                        for pixel in pixels.as_chunks_mut::<4>().0 {
                            pixel.swap(0, 2);
                        }
                    }
                    frame_sink(WgpuFrame::Readback(RenderFrame {
                        pixels,
                        size: frame_size,
                        serial,
                        generation: cx.generation,
                    }));
                    stats.displayed += 1;
                    (event_sink)(RenderEvent::Stats(*stats));
                }
                #[cfg(target_vendor = "apple")]
                TargetBacking::Surface { surface } => {
                    frame_sink(WgpuFrame::Surface {
                        surface: SharedIOSurface(surface.clone()),
                        size: slot.size,
                        serial,
                        generation: cx.generation,
                    });
                    *shown = Some(index);
                    stats.displayed += 1;
                    (event_sink)(RenderEvent::Stats(*stats));
                }
            },
            Err(error) => {
                if let TargetBacking::Readback { buffer, .. } = &slot.backing {
                    buffer.unmap();
                }
                (event_sink)(RenderEvent::Error(RenderError::new(
                    "ERR_NSH_RENDER_DEVICE_LOST",
                    format!("frame completion failed: {error}"),
                )));
            }
        }
    }
}

#[cfg(all(test, target_vendor = "apple"))]
mod tests {
    use super::*;

    #[test]
    fn metal_targets_use_iosurfaces_without_readback_buffers() {
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        let events: EventSink = Arc::new(|_| {});
        let cx = domain.context(events).expect("Metal test device");
        assert_eq!(cx.target_format(), wgpu::TextureFormat::Bgra8Unorm);
        let slots = targets(&cx.device, PhysicalSize::new(64, 32), cx.target_format());
        assert_eq!(slots.len(), 3);
        assert!(slots.iter().all(|slot| {
            matches!(slot.backing, TargetBacking::Surface { .. }) && !slot.in_flight
        }));
    }
}
