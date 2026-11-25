//! Asynchronous texel readback: staged texture-to-buffer copies recorded
//! into the frame's own submission, a pooled set of staging buffers and
//! delivery of the tightly packed bytes once the map completes.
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
//! restart the device. A device restart drops every pending request and the
//! whole buffer pool ([`ReadbackService::drop_generation`]): buffers of the
//! old device must never be reused on the new one, and results of the old
//! generation are never delivered.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nsh_render::{MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult, RenderError};

use crate::{EventSink, RenderEvent};

/// Error code of a request whose byte payload exceeds [`MAX_READBACK_BYTES`].
pub(crate) const ERR_READBACK_TOO_LARGE: &str = "ERR_NSH_RENDER_READBACK_TOO_LARGE";
/// Error code of a request whose rectangle leaves the source texture.
pub(crate) const ERR_READBACK_OUT_OF_BOUNDS: &str = "ERR_NSH_RENDER_READBACK_OUT_OF_BOUNDS";
/// Error code of a request on a format the service cannot copy.
pub(crate) const ERR_READBACK_UNSUPPORTED_FORMAT: &str =
    "ERR_NSH_RENDER_READBACK_UNSUPPORTED_FORMAT";

/// One in-flight readback: the copy is recorded (and, once its frame is
/// submitted, queued for mapping); the map has not completed.
struct PendingReadback {
    buffer: wgpu::Buffer,
    request: ReadbackRequest,
    generation: u64,
    serial: u64,
    bytes_per_texel: u32,
    padded_bytes_per_row: u32,
    /// The map completion flag, registered by [`ReadbackService::submit`];
    /// `None` while the owning frame is not submitted yet.
    ready: Option<Arc<AtomicBool>>,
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

/// The worker's readback state: the staging-buffer pool and the in-flight
/// requests of the current device generation.
pub(crate) struct ReadbackService {
    device: Option<Arc<wgpu::Device>>,
    pending: Vec<PendingReadback>,
    pool: Vec<wgpu::Buffer>,
}

impl ReadbackService {
    pub(crate) fn new() -> Self {
        Self {
            device: None,
            pending: Vec::new(),
            pool: Vec::new(),
        }
    }

    /// Points the service at a freshly acquired device. Called by the worker
    /// on every established generation, after the previous generation's
    /// state was dropped with [`Self::drop_generation`].
    pub(crate) fn set_device(&mut self, device: Arc<wgpu::Device>) {
        self.device = Some(device);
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
                ERR_READBACK_UNSUPPORTED_FORMAT,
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
                ERR_READBACK_OUT_OF_BOUNDS,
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
                ERR_READBACK_TOO_LARGE,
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
        let Some(device) = self.device.clone() else {
            // The worker always sets the device before recording a frame.
            return;
        };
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
    /// queue — and its completion then also covers the copy.
    pub(crate) fn submit(&mut self) {
        for pending in &mut self.pending {
            if pending.ready.is_some() {
                continue;
            }
            let ready = Arc::new(AtomicBool::new(false));
            // The callback only flags completion; the bytes are read on the
            // worker thread in `poll`. A failed map (a lost device) never
            // sets the flag: the entry is then dropped by `drop_generation`
            // without a result — a readback failure never restarts the
            // device.
            pending.buffer.slice(..).map_async(wgpu::MapMode::Read, {
                let ready = ready.clone();
                move |result| ready.store(result.is_ok(), Ordering::Release)
            });
            pending.ready = Some(ready);
        }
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
    pub(crate) fn poll(&mut self, device: &wgpu::Device) -> Vec<ReadbackResult> {
        let _ = device.poll(wgpu::PollType::Poll);
        let mut results = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            let ready = self.pending[index]
                .ready
                .as_ref()
                .is_some_and(|ready| ready.load(Ordering::Acquire));
            if !ready {
                index += 1;
                continue;
            }
            let pending = self.pending.swap_remove(index);
            if let Some(result) = pending.collect(&mut self.pool) {
                results.push(result);
            }
        }
        results
    }

    /// Drops every pending request and the whole buffer pool on a device
    /// restart. A worker records only on its current generation, so all of
    /// it belongs to the dropped one: buffers of the old device must never
    /// be reused on the new one, and results of the old generation are
    /// never delivered.
    pub(crate) fn drop_generation(&mut self, generation: u64) {
        log::debug!(
            "dropping {} pending readbacks and {} pooled buffers of generation {generation}",
            self.pending.len(),
            self.pool.len(),
        );
        self.pending.clear();
        self.pool.clear();
        self.device = None;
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
    use std::sync::Arc;

    use nsh_render::PhysicalSize;

    use super::*;
    use crate::{EventSink, WgpuDeviceDomain, WgpuOptions};

    #[test]
    fn dropping_a_generation_discards_its_pending_readbacks_and_buffer_pool() {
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
        let mut service = ReadbackService::new();
        service.set_device(cx.device.clone());
        let request = |request| ReadbackRequest {
            request,
            origin: [0, 0],
            size: PhysicalSize::new(1, 1),
        };
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback lifecycle test"),
            });
        service.record(
            &mut encoder,
            &texture,
            request(1),
            cx.generation,
            1,
            &events,
        );
        assert_eq!(service.pending.len(), 1, "the request is pending");

        // A restart drops the whole generation: pending requests and the
        // staging buffers that belong to the dead device go with it, so no
        // result of the old generation can ever be delivered.
        service.drop_generation(cx.generation);
        assert!(service.pending.is_empty());
        assert!(service.pool.is_empty());
        assert!(service.device.is_none());
        assert!(service.poll(&cx.device).is_empty());

        // Until the worker points the service at the new generation's
        // device, a record is dropped silently rather than using a buffer
        // of the previous one.
        let mut encoder = cx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback lifecycle test"),
            });
        service.record(
            &mut encoder,
            &texture,
            request(2),
            cx.generation,
            2,
            &events,
        );
        assert!(service.pending.is_empty());
    }
}
