//! Asynchronous texel readback: staged texture-to-buffer copies recorded
//! into the frame's own submission, a pooled set of staging buffers and
//! delivery of the tightly packed bytes once the map completes.
//!
//! One service belongs to one device generation: it is created with the
//! generation's device and dropped with the generation, so staging buffers
//! of a dead device can never be reused and its pending results are never
//! delivered.
//!
//! A request's copy is recorded into the same encoder — and therefore the
//! same submission — as the frame that issued it, so the delivered bytes are
//! exactly what that frame contained. The result carries the requesting
//! frame's `(generation, serial)` and is delivered from the worker's
//! per-turn device poll, one to three frames later; the service makes no
//! sub-frame promise.
//!
//! Recording never fails: an invalid request is reported as one
//! [`RenderEvent::Error`] and dropped, so a readback mistake can never
//! restart the device. A device restart drops the whole service with its
//! generation: buffers of the old device must never be reused on the new
//! one, and results of the old generation are never delivered.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use crossbeam_channel::Sender;

use nsh_render_core::{RenderError, protocol::codes};
use nsh_render_runtime::{MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult};

use crate::{EventSink, RenderEvent};

/// A map has been registered and its callback has not run yet.
const MAP_PENDING: u8 = 0;
/// The map completed successfully; the bytes may be read.
const MAP_READY: u8 = 1;
/// The map failed (a lost device); the request is dropped without a read
/// and without an `unmap`.
const MAP_FAILED: u8 = 2;

/// One in-flight readback: the copy is recorded (and, once its frame is
/// submitted, queued for mapping); the map has not completed.
struct PendingReadback {
    buffer: wgpu::Buffer,
    request: ReadbackRequest,
    generation: u64,
    serial: u64,
    bytes_per_texel: u32,
    padded_bytes_per_row: u32,
    /// The map completion flag, registered by [`TexelReadbackService::submit`];
    /// `None` while the owning frame is not submitted yet.
    ready: Option<Arc<AtomicU8>>,
}

impl PendingReadback {
    /// Reads the mapped buffer out into tightly packed rows, unmaps it and
    /// returns it to the pool. Only called once the map completed. Returns
    /// `None` when the buffer went away with its device before the read —
    /// the result is dropped, never half-delivered.
    fn collect(self, pool: &mut Vec<wgpu::Buffer>) -> Option<ReadbackResult> {
        let row_len = (self.request.size.width * self.bytes_per_texel) as usize;
        let mut bytes = vec![0_u8; row_len * self.request.size.height as usize];
        // wgpu may report a map as completed for a buffer a device teardown
        // has since destroyed; reading such a buffer panics inside wgpu.
        // Turn that into a dropped result: a readback failure must never
        // take the worker down. The buffer is dropped, not pooled — its
        // map state is uncertain.
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mapped = self.buffer.slice(..).get_mapped_range();
            for (row, out) in bytes.chunks_exact_mut(row_len).enumerate() {
                let start = row * self.padded_bytes_per_row as usize;
                out.copy_from_slice(&mapped[start..start + row_len]);
            }
        }));
        if read.is_err() {
            log::warn!(
                "dropping readback request {}: its staging buffer went away with the device",
                self.request.request
            );
            return None;
        }
        self.buffer.unmap();
        pool.push(self.buffer);
        Some(ReadbackResult {
            request: self.request.request,
            generation: self.generation,
            serial: self.serial,
            origin: self.request.origin,
            size: self.request.size,
            bytes_per_texel: self.bytes_per_texel,
            bytes,
        })
    }
}

/// One device generation's texel readback state: the staging-buffer pool
/// and the in-flight requests that belong to that generation.
pub(crate) struct TexelReadbackService {
    pending: Vec<PendingReadback>,
    pool: Vec<wgpu::Buffer>,
    /// Bytes delivered to the scene since this generation started. This is
    /// scene data (a pick's id, depth, normal or UV), kept separate from the
    /// presentation readback a CPU-readback target costs: the two answer
    /// different questions and a zero-copy frame must still report its
    /// scene-side copies.
    bytes_read: u64,
    /// Declared last so the staging buffers above always drop before the
    /// device they belong to, even when the service is dropped on its own
    /// (outside a `DeviceGeneration`'s field order).
    device: Arc<wgpu::Device>,
}

impl TexelReadbackService {
    /// A service for `device`'s generation: it starts with no pending
    /// requests and no pooled buffers.
    pub(crate) fn new(device: Arc<wgpu::Device>) -> Self {
        Self {
            pending: Vec::new(),
            pool: Vec::new(),
            bytes_read: 0,
            device,
        }
    }

    /// Bytes this generation delivered to the scene's readback callback.
    pub(crate) fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Records the request's copy into `encoder` and holds the staging
    /// buffer until its map completes. An invalid request is reported as one
    /// error event and dropped: recording is on the render hot path and
    /// never fails, so a readback mistake can never restart the device.
    ///
    /// The buffer's map is registered by [`Self::submit`], once the frame
    /// carrying this copy is on the queue.
    pub(crate) fn record(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        request: ReadbackRequest,
        generation: u64,
        serial: u64,
        events: &EventSink,
    ) {
        let reject = |error: RenderError| (events)(RenderEvent::Error(error));
        let size = request.size;
        if size.is_empty() {
            reject(RenderError::invalid(format!(
                "readback request {} has an empty extent",
                request.request
            )));
            return;
        }
        let format = texture.format();
        let Some(bytes_per_texel) = copyable_bytes_per_texel(format) else {
            reject(RenderError::new(
                codes::READBACK_UNSUPPORTED_FORMAT,
                format!(
                    "readback request {} on a {format:?} texture: the format is not copyable per texel",
                    request.request
                ),
            ));
            return;
        };
        let extent = texture.size();
        let end_x = u64::from(request.origin[0]) + u64::from(size.width);
        let end_y = u64::from(request.origin[1]) + u64::from(size.height);
        if end_x > u64::from(extent.width) || end_y > u64::from(extent.height) {
            reject(RenderError::new(
                codes::READBACK_OUT_OF_BOUNDS,
                format!(
                    "readback request {} reads {}x{} at {:?} of a {}x{} texture",
                    request.request,
                    size.width,
                    size.height,
                    request.origin,
                    extent.width,
                    extent.height
                ),
            ));
            return;
        }
        let bytes = u64::from(size.width) * u64::from(size.height) * u64::from(bytes_per_texel);
        if bytes > u64::from(MAX_READBACK_BYTES) {
            reject(RenderError::new(
                codes::READBACK_TOO_LARGE,
                format!(
                    "readback request {} asks for {bytes} bytes, over the {MAX_READBACK_BYTES} limit",
                    request.request
                ),
            ));
            return;
        }
        let padded_bytes_per_row =
            (size.width * bytes_per_texel).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let required = u64::from(padded_bytes_per_row) * u64::from(size.height);
        let device = self.device.clone();
        let buffer = self.take_buffer(&device, required);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: request.origin[0],
                    y: request.origin[1],
                    z: 0,
                },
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
        self.pending.push(PendingReadback {
            buffer,
            request,
            generation,
            serial,
            bytes_per_texel,
            padded_bytes_per_row,
            ready: None,
        });
    }

    /// Registers the map of every recorded request whose frame was just
    /// submitted. Called by the worker right after the frame's submission:
    /// wgpu refuses to submit a command buffer that uses a buffer with a
    /// pending map, so the map is registered only once its copy is on the
    /// queue — and its completion then also covers the copy. A completed
    /// map wakes the worker, so the result is delivered on the next turn
    /// instead of on the poll's cadence.
    pub(crate) fn submit(&mut self, wake: Sender<crate::WorkerMessage>) {
        let mut index = 0;
        while index < self.pending.len() {
            if self.pending[index].ready.is_some() {
                index += 1;
                continue;
            }
            let pending = &mut self.pending[index];
            let ready = Arc::new(AtomicU8::new(MAP_PENDING));
            // The callback records success or failure; the bytes are read on
            // the worker thread in `poll`. A failed map (a lost device) is
            // dropped by the poll without a result — a readback failure
            // never restarts the device.
            //
            // A device can be lost between the frame's recording and this
            // submission. wgpu reports a map on a destroyed buffer as a
            // validation panic, so register it defensively: a lost device
            // must not take the worker down before its bounded recovery
            // runs. The broken request is dropped here rather than left
            // unmapped and pending forever.
            let mapped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pending.buffer.slice(..).map_async(wgpu::MapMode::Read, {
                    let ready = ready.clone();
                    let wake = wake.clone();
                    move |result| {
                        ready.store(
                            if result.is_ok() {
                                MAP_READY
                            } else {
                                MAP_FAILED
                            },
                            Ordering::Release,
                        );
                        let _ = wake.try_send(crate::WorkerMessage::Wake);
                    }
                });
            }));
            if mapped.is_err() {
                log::warn!(
                    "dropping readback request {} recorded on a device lost before its map was registered",
                    self.pending[index].request.request
                );
                self.pending.swap_remove(index);
                continue;
            }
            self.pending[index].ready = Some(ready);
            index += 1;
        }
    }

    /// Whether a recorded request is still waiting for its result. A
    /// worker with a pending readback keeps its clock running: the result
    /// may change what the scene draws next.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Takes a pooled buffer of at least `required` bytes, allocating one
    /// when the pool has none that fits. Larger is fine: the copy writes at
    /// the padded row stride and never past `required`.
    fn take_buffer(&mut self, device: &wgpu::Device, required: u64) -> wgpu::Buffer {
        let index = self
            .pool
            .iter()
            .position(|buffer| buffer.size() >= required);
        if let Some(index) = index {
            return self.pool.swap_remove(index);
        }
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nsh-render readback staging"),
            size: required,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
    }

    /// Polls the device (this is the worker's per-turn poll: wgpu fires the
    /// device-lost callback from it) and collects every completed map. Each
    /// result carries the requesting frame's `(generation, serial)`.
    pub(crate) fn poll(
        &mut self,
        device: &wgpu::Device,
        lost: impl Fn() -> bool,
    ) -> Vec<ReadbackResult> {
        let _ = device.poll(wgpu::PollType::Poll);
        // The poll above may itself report the loss: check after it.
        if lost() {
            // The device died before this generation's pending copies could
            // be read. Drop them instead of touching buffers that went with
            // it: the restart drops the whole service anyway, and a scene
            // must never receive a result from a superseded generation.
            self.pending.clear();
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            let status = self.pending[index]
                .ready
                .as_ref()
                .map_or(MAP_PENDING, |ready| ready.load(Ordering::Acquire));
            match status {
                MAP_PENDING => {
                    index += 1;
                    continue;
                }
                MAP_FAILED => {
                    // Never read or unmap a buffer whose map failed: the
                    // request is released, and a readback failure never
                    // restarts the device.
                    log::debug!(
                        "dropping readback request {}: its map failed",
                        self.pending[index].request.request
                    );
                    self.pending.swap_remove(index);
                    continue;
                }
                _ => {}
            }
            let pending = self.pending.swap_remove(index);
            if let Some(result) = pending.collect(&mut self.pool) {
                self.bytes_read = self.bytes_read.saturating_add(result.bytes.len() as u64);
                results.push(result);
            }
        }
        results
    }
}

impl Drop for TexelReadbackService {
    fn drop(&mut self) {
        // The buffers belong to the device this service was created with;
        // dropping the service with its generation is what keeps them from
        // ever being reused on its successor.
        if !self.pending.is_empty() || !self.pool.is_empty() {
            log::debug!(
                "dropping {} pending readbacks and {} pooled buffers with their generation",
                self.pending.len(),
                self.pool.len(),
            );
        }
    }
}

/// The per-texel byte count of a format this service can copy, or `None`.
/// Depth and stencil formats are unsupported (their copy layout is
/// backend-specific), and so are block-compressed formats, whose copy unit
/// is a block rather than a texel and would not be tightly packed per texel.
fn copyable_bytes_per_texel(format: wgpu::TextureFormat) -> Option<u32> {
    if format.has_depth_aspect() || format.has_stencil_aspect() {
        return None;
    }
    if format.block_dimensions() != (1, 1) {
        return None;
    }
    format.block_copy_size(None)
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use nsh_render_core::PhysicalSize;

    use super::*;
    use crate::{EventSink, WgpuDeviceDomain, WgpuOptions};

    #[test]
    fn a_generations_readback_state_is_private_to_that_generation() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..Default::default()
        });
        let events: EventSink = Arc::new(|_| {});
        let cx = domain.acquire(0, events.clone()).expect("a test adapter");
        let texture = cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback lifecycle test"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut service = TexelReadbackService::new(cx.device.clone());
        assert!(service.pending.is_empty());
        assert!(service.pool.is_empty());
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback lifecycle test"),
            });
        service.record(
            &mut encoder,
            &texture,
            ReadbackRequest {
                request: 1,
                origin: [0, 0],
                size: PhysicalSize::new(1, 1),
            },
            cx.generation,
            1,
            &events,
        );
        assert_eq!(service.pending.len(), 1, "the request is pending");

        // A restart drops the whole generation and with it this service:
        // its successor starts empty, so no staging buffer of the dead
        // device is reused and no result of the old generation is delivered.
        drop(service);
        let successor = TexelReadbackService::new(cx.device.clone());
        assert!(successor.pending.is_empty());
        assert!(successor.pool.is_empty());
    }

    #[test]
    fn scene_readback_bytes_are_counted_apart_from_presentation() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..Default::default()
        });
        let events: EventSink = Arc::new(|_| {});
        let Ok(cx) = domain.acquire(0, events.clone()) else {
            return;
        };
        let texture = cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("scene readback bytes test"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut service = TexelReadbackService::new(cx.device.clone());
        assert_eq!(service.bytes_read(), 0);
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("scene readback bytes test"),
            });
        service.record(
            &mut encoder,
            &texture,
            ReadbackRequest {
                request: 1,
                origin: [0, 0],
                size: PhysicalSize::new(1, 1),
            },
            cx.generation,
            1,
            &events,
        );
        cx.queue.submit([encoder.finish()]);
        let (wake, _wake_rx) = crossbeam_channel::unbounded();
        service.submit(wake);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let results = service.poll(&cx.device, || false);
            if !results.is_empty() {
                assert_eq!(results.len(), 1);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the scene readback"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // The request asked for one RGBA8 texel; presentation readback (a
        // separate statistic) was never involved.
        assert_eq!(service.bytes_read(), 4);
        assert!(!service.has_pending());
    }

    /// A map callback that reported failure releases the request: it is
    /// neither read nor returned to the staging pool, and it never blocks
    /// the pipeline again.
    #[test]
    fn a_failed_map_is_dropped_without_a_read_or_a_pooled_buffer() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..Default::default()
        });
        let events: EventSink = Arc::new(|_| {});
        let Ok(cx) = domain.acquire(0, events) else {
            return;
        };
        let mut service = TexelReadbackService::new(cx.device.clone());
        let buffer = cx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("failed map staging"),
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        service.pending.push(PendingReadback {
            buffer,
            request: ReadbackRequest {
                request: 7,
                origin: [0, 0],
                size: PhysicalSize::new(1, 1),
            },
            generation: cx.generation,
            serial: 1,
            bytes_per_texel: 4,
            padded_bytes_per_row: 4,
            ready: Some(Arc::new(AtomicU8::new(MAP_FAILED))),
        });
        assert!(service.poll(&cx.device, || false).is_empty());
        assert!(!service.has_pending(), "the failed request was released");
        assert!(
            service.pool.is_empty(),
            "a buffer whose map failed is never pooled for reuse"
        );
    }
}
