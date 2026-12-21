//! The stage 2 adapter: a host-owned [`Targets`] pool rendered into by a
//! wgpu worker.
//!
//! In stage 1 the worker owns its presentation memory and hands frames to
//! the host through the [`FrameOutlet`](nsh_render_core::FrameOutlet). Stage
//! 2 inverts that flow: the host owns the slots, the worker acquires one,
//! imports its platform handle into a `wgpu::Texture` and submits the lease
//! back once the GPU finishes the frame.
//!
//! # Import cache
//!
//! Importing an IOSurface into Metal is not free, and a source reuses the
//! host's slots frame after frame. Each slot's import is therefore cached by
//! `slot_index` and reused while its `(size, format, sample_count)` still
//! matches. A pool rebuild — a resize or a device restart — bumps the host's
//! `pool_generation`; the first acquire of the new generation drops every
//! cached import (they describe surfaces the host no longer hands out) and
//! re-imports the new extent's surfaces.
//!
//! The cache belongs to one device generation. A device restart drops the
//! whole [`DeviceGeneration`](crate::worker::generation::DeviceGeneration),
//! which drops this adapter before its `WgpuContext`: every imported texture
//! dies with the Metal device it was created on while the host's own
//! surfaces survive. In-flight leases are dropped unsubmitted at the same
//! moment, so each slot returns to the host's pool rather than leaking.
//!
//! # Multisampling
//!
//! Host targets are always single-sampled (the presentation surface is not a
//! multisampled texture), so `TargetDescription::sample_count` is always
//! `1` for an IOSurface or a shared texture. The render-pass sample count is
//! the worker's negotiated grant
//! ([`WgpuContext::capabilities`](crate::WgpuContext::capabilities)); at more
//! than one sample the pass renders into a cached multisampled attachment
//! and resolves into the imported single-sampled surface, reusing the worker
//! pool's [`MsaaTarget`].
//!
//! # Completion
//!
//! Submission is non-blocking, exactly like stage 1: the worker stashes the
//! lease and registers [`wgpu::Queue::on_submitted_work_done`], whose
//! callback sends the flight id to the worker's completion channel and wakes
//! it. [`HostTargets::take`] hands the lease back for submission when the
//! worker collects the completion.

use std::{collections::HashMap, sync::Arc, time::Instant};

#[cfg(target_os = "linux")]
use ash::vk;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crossbeam_channel::{Receiver, Sender};
use nsh_render_core::{AcquiredTarget, PhysicalSize, PresentMode, TargetDescription, Targets};
#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
use nsh_render_core::{FrameFormat, TargetHandle};

#[cfg(not(target_os = "windows"))]
use crate::WorkerMessage;
#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
use crate::present::MsaaTarget;
use crate::present::PresenterFacts;
#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
use crate::present::multisample_target;
#[cfg(target_os = "windows")]
use crate::present::shared_texture::adopt_shared_texture;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::HANDLE;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ID3D12Device, ID3D12Fence, ID3D12Resource,
};

/// What one acquire attempt found.
#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
pub(crate) enum AcquireOutcome {
    /// A slot's texture is imported (or was cached) and ready to render
    /// into. Boxed so a ready frame does not dwarf the variantless outcomes.
    Ready(Box<HostFrame>),
    /// Every slot is still held by the presentation side.
    Busy,
    /// The host grants no extent (a suspended or zero-sized viewport).
    Empty,
    /// This backend cannot import the host's handle yet.
    Unsupported,
}

/// One acquired host target, imported onto the worker's device.
pub(crate) struct HostFrame {
    /// The lease; submitted back once the frame's GPU work completes.
    pub(crate) target: AcquiredTarget,
    /// The presentable imported texture, kept alive while the frame flies.
    pub(crate) texture: wgpu::Texture,
    /// The colour attachment: the multisampled texture at more than one
    /// sample, else the presentable view.
    pub(crate) attachment: wgpu::TextureView,
    /// The single-sample view a multisampled pass resolves into.
    pub(crate) resolve_target: Option<wgpu::TextureView>,
    /// Keeps the multisampled texture alive for the frame.
    pub(crate) _msaa_texture: Option<wgpu::Texture>,
    /// The target's physical extent.
    pub(crate) size: PhysicalSize,
    /// The target's texel format.
    pub(crate) format: wgpu::TextureFormat,
    /// The render attachment's sample count (`1`: no MSAA).
    pub(crate) sample_count: u32,
    /// Which of the host's slots this frame occupies (the profiler's ring).
    pub(crate) slot_index: usize,
    /// The shared texture a copy-mode Windows frame is copied into; `None`
    /// when the frame renders into the host's shared texture directly.
    #[cfg(target_os = "windows")]
    pub(crate) copy_target: Option<wgpu::Texture>,
    /// The host's `produced` fence, opened on the worker's device: the frame
    /// signals it so the host's GPU waits for the frame's writes.
    #[cfg(target_os = "windows")]
    pub(crate) produced: ID3D12Fence,
    /// The value to signal on [`Self::produced`] for this frame.
    #[cfg(target_os = "windows")]
    pub(crate) fence_value: u64,
    /// Linux: whether the imported image was released to the external
    /// consumer and needs an acquire barrier before its next render.
    #[cfg(target_os = "linux")]
    pub(crate) released: Arc<AtomicBool>,
}

/// One slot's imported texture and the cached attachments beside it.
#[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
struct ImportedTarget {
    /// The presentable texture: an imported IOSurface on Apple, the host's
    /// shared resource (or the worker's private render target) on Windows,
    /// an imported DMA-BUF on Linux.
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// The host's shared texture a copy-mode Windows frame is copied into;
    /// `None` elsewhere and when the host's resource is the render target.
    #[cfg(target_os = "windows")]
    copy_target: Option<wgpu::Texture>,
    /// The multisampled attachment; `None` at one sample.
    msaa: Option<MsaaTarget>,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
    sample_count: u32,
    /// Linux: whether the imported DMA-BUF image was released to the
    /// external consumer.
    #[cfg(target_os = "linux")]
    released: Arc<AtomicBool>,
}

/// One submitted frame still owned by the worker: the lease returns to the
/// host on completion, and the imported texture must outlive the GPU work.
pub(crate) struct InFlightTarget {
    /// The lease, submitted when the completed frame is collected.
    pub(crate) target: AcquiredTarget,
    /// Keeps the imported texture alive while the frame is in flight.
    _texture_keepalive: wgpu::Texture,
    /// Keeps the multisampled attachment alive while the frame is in
    /// flight, even if an immediate resize drops the per-slot import cache.
    _msaa_keepalive: Option<wgpu::Texture>,
    /// When the frame was submitted (the pacing window's base).
    pub(crate) submitted_at: Instant,
}

/// A completion callback's report: the flight it names, when the callback
/// fired and whether the GPU work succeeded.
pub(crate) type HostCompletion = (u64, Instant, Result<(), String>);

/// The host-owned target adapter of one device generation.
pub(crate) struct HostTargets {
    /// The host's pool.
    targets: Arc<dyn Targets>,
    /// The description the last acquire observed: the authority for the
    /// extent, format and sample count this generation renders at.
    description: TargetDescription,
    /// The host pool generation the import cache belongs to.
    #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
    pool_generation: u64,
    /// One imported texture per host slot, indexed by `slot_index`.
    #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
    imports: Vec<Option<ImportedTarget>>,
    /// The host's `produced` fence, opened on the worker's device once per
    /// host pool generation. The `consumed` fence needs no worker-side open:
    /// the host's own pool checks `GetCompletedValue` in `claim_slot`.
    #[cfg(target_os = "windows")]
    produced_fence: Option<ID3D12Fence>,
    /// Submitted frames awaiting their GPU completion, keyed by flight id.
    in_flight: HashMap<u64, InFlightTarget>,
    /// The next flight id; monotonic for the lifetime of the generation.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    next_flight_id: u64,
    /// Where a completion callback reports its flight.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    completed_tx: Sender<HostCompletion>,
    /// The completions the worker drains each turn.
    completed: Receiver<HostCompletion>,
    /// Linux: Stage 2 sync-fd submissions whose `on_submitted_work_done`
    /// callback still owns the host textures and exported semaphore. Counted
    /// as in-flight so the worker keeps polling until that callback runs.
    #[cfg(target_os = "linux")]
    pending_sync: Arc<AtomicUsize>,
}

impl HostTargets {
    /// Wraps the host's pool for one device generation.
    pub(crate) fn new(targets: Arc<dyn Targets>) -> Self {
        let description = targets.description();
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        Self {
            targets,
            description,
            #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
            pool_generation: description.pool_generation,
            #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "linux"))]
            imports: Vec::new(),
            #[cfg(target_os = "windows")]
            produced_fence: None,
            in_flight: HashMap::new(),
            next_flight_id: 1,
            completed_tx,
            completed,
            #[cfg(target_os = "linux")]
            pending_sync: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The target shape the host currently grants.
    pub(crate) fn description(&self) -> TargetDescription {
        self.description
    }

    /// The presenter facts a stats snapshot reports for host-owned frames.
    pub(crate) fn facts(&self) -> PresenterFacts {
        let description = self.description;
        // The host surface's import path is the platform's zero-copy path:
        // an IOSurface on Apple, a shared texture on Windows and a CPU
        // readback everywhere else.
        #[cfg(target_vendor = "apple")]
        let present_mode = PresentMode::IoSurface;
        #[cfg(target_os = "windows")]
        let present_mode = PresentMode::SharedTexture;
        #[cfg(target_os = "linux")]
        let present_mode = PresentMode::DmaBuf;
        #[cfg(not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")))]
        let present_mode = PresentMode::Readback;
        #[cfg(target_os = "linux")]
        let pending_sync = self.pending_sync.load(Ordering::Acquire);
        #[cfg(not(target_os = "linux"))]
        let pending_sync = 0;
        PresenterFacts {
            present_mode,
            zero_copy: cfg!(any(
                target_vendor = "apple",
                target_os = "windows",
                target_os = "linux"
            )),
            readback_bytes: 0,
            target: description.size,
            target_bytes: description.bytes_per_target(),
            pool_slots: u32::try_from(description.slot_count).unwrap_or(u32::MAX),
            pool_in_flight: u32::try_from(self.in_flight.len() + pending_sync).unwrap_or(u32::MAX),
        }
    }

    /// Whether a submitted host frame is still in flight.
    pub(crate) fn any_in_flight(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            !self.in_flight.is_empty() || self.pending_sync.load(Ordering::Acquire) > 0
        }
        #[cfg(not(target_os = "linux"))]
        {
            !self.in_flight.is_empty()
        }
    }

    /// The shared counter of Linux sync-fd submissions whose completion
    /// callback still owns keepalive resources.
    #[cfg(target_os = "linux")]
    pub(crate) fn pending_sync(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.pending_sync)
    }

    /// Acquires a host target and returns its imported attachment.
    ///
    /// A cached import is reused when the slot's extent, format and render
    /// sample count still match; a generation bump drops every cached import
    /// first. The host's description is the authority for the extent, not the
    /// viewport's requested size.
    ///
    /// `sample_count` is the worker's negotiated render-pass sample count.
    /// The host surface itself is single-sampled (`description.sample_count`
    /// is `1` for an IOSurface or a shared texture), so at more than one
    /// sample the frame renders into a cached [`MsaaTarget`] and resolves
    /// into the imported surface.
    pub(crate) fn acquire_and_import(
        &mut self,
        device: &wgpu::Device,
        sample_count: u32,
    ) -> AcquireOutcome {
        let description = self.targets.description();
        self.description = description;
        if description.size.is_empty() {
            return AcquireOutcome::Empty;
        }
        // The render-pass sample count is the worker's grant, never the
        // host surface's own (always single-sampled) description.
        let sample_count = sample_count.max(1);
        #[cfg(target_vendor = "apple")]
        {
            self.acquire_apple(device, sample_count, description)
        }
        #[cfg(target_os = "windows")]
        {
            self.acquire_windows(device, sample_count, description)
        }
        #[cfg(target_os = "linux")]
        {
            self.acquire_linux(device, sample_count, description)
        }
        #[cfg(not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")))]
        {
            // No backend can render into a host handle off Apple, Windows
            // and Linux; a portable presenter keeps stage 1's own pool.
            let _ = (device, sample_count, description);
            AcquireOutcome::Unsupported
        }
    }

    /// The Apple acquire path: an IOSurface lease imported onto the Metal
    /// device, cached per slot.
    #[cfg(target_vendor = "apple")]
    fn acquire_apple(
        &mut self,
        device: &wgpu::Device,
        sample_count: u32,
        description: TargetDescription,
    ) -> AcquireOutcome {
        let Some(mut target) = self.targets.acquire() else {
            return AcquireOutcome::Busy;
        };
        // A rebuilt host pool hands out new surfaces: cached imports of the
        // old generation belong to surfaces it no longer grants.
        if target.pool_generation() != self.pool_generation {
            self.pool_generation = target.pool_generation();
            self.imports.clear();
        }
        let size = target.size();
        let Some(format) = texture_format(description.format) else {
            // The host granted a format the Metal import has no layout for.
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        let sample_count = sample_count.max(1);
        let index = target.slot_index();
        if let Some(imported) = self.imports.get(index).and_then(Option::as_ref)
            && imported.size == size
            && imported.format == format
            && imported.sample_count == sample_count
        {
            return AcquireOutcome::Ready(Box::new(Self::frame(target, index, imported)));
        }
        let ptr = match target.handle() {
            TargetHandle::IoSurface(ptr) => ptr,
            // A CPU-pixel lease has no texture to import: this backend
            // renders on the GPU and cannot write the host's mapped bytes.
            _ => {
                drop(target);
                return AcquireOutcome::Unsupported;
            }
        };
        let Some(texture) = super::iosurface::import_raw_surface(device, ptr, size, format) else {
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let msaa =
            (sample_count > 1).then(|| multisample_target(device, size, format, sample_count));
        let imported = ImportedTarget {
            texture,
            view,
            msaa,
            size,
            format,
            sample_count,
        };
        let frame = Self::frame(target, index, &imported);
        if self.imports.len() <= index {
            self.imports.resize_with(index + 1, || None);
        }
        self.imports[index] = Some(imported);
        AcquireOutcome::Ready(Box::new(frame))
    }

    /// Builds one frame's attachment handles from a cached import.
    #[cfg(target_vendor = "apple")]
    fn frame(target: AcquiredTarget, index: usize, imported: &ImportedTarget) -> HostFrame {
        let (attachment, resolve_target, msaa_texture) = match &imported.msaa {
            Some(msaa) => (
                msaa.view.clone(),
                Some(imported.view.clone()),
                Some(msaa._texture.clone()),
            ),
            None => (imported.view.clone(), None, None),
        };
        HostFrame {
            target,
            texture: imported.texture.clone(),
            attachment,
            resolve_target,
            _msaa_texture: msaa_texture,
            size: imported.size,
            format: imported.format,
            sample_count: imported.sample_count,
            slot_index: index,
        }
    }

    /// The Linux acquire path: a host-owned DMA-BUF lease imported into a
    /// Vulkan texture on the worker's device, cached per slot.
    #[cfg(target_os = "linux")]
    fn acquire_linux(
        &mut self,
        device: &wgpu::Device,
        sample_count: u32,
        description: TargetDescription,
    ) -> AcquireOutcome {
        let Some(mut target) = self.targets.acquire() else {
            return AcquireOutcome::Busy;
        };
        if target.pool_generation() != self.pool_generation {
            self.pool_generation = target.pool_generation();
            self.imports.clear();
        }
        let size = target.size();
        if size.is_empty() {
            drop(target);
            return AcquireOutcome::Empty;
        }
        let Some(format) = texture_format(description.format) else {
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        let sample_count = sample_count.max(1);
        let index = target.slot_index();
        if let Some(imported) = self.imports.get(index).and_then(Option::as_ref)
            && imported.size == size
            && imported.format == format
            && imported.sample_count == sample_count
        {
            return AcquireOutcome::Ready(Box::new(Self::frame_linux(target, index, imported)));
        }
        let Some((texture, released)) = import_dmabuf_target(device, &mut target, size, format)
        else {
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let msaa =
            (sample_count > 1).then(|| multisample_target(device, size, format, sample_count));
        let imported = ImportedTarget {
            texture,
            view,
            msaa,
            size,
            format,
            sample_count,
            released,
        };
        let frame = Self::frame_linux(target, index, &imported);
        if self.imports.len() <= index {
            self.imports.resize_with(index + 1, || None);
        }
        self.imports[index] = Some(imported);
        AcquireOutcome::Ready(Box::new(frame))
    }

    /// Builds one Linux frame's attachment handles from a cached import.
    #[cfg(target_os = "linux")]
    fn frame_linux(target: AcquiredTarget, index: usize, imported: &ImportedTarget) -> HostFrame {
        let (attachment, resolve_target, msaa_texture) = match &imported.msaa {
            Some(msaa) => (
                msaa.view.clone(),
                Some(imported.view.clone()),
                Some(msaa._texture.clone()),
            ),
            None => (imported.view.clone(), None, None),
        };
        HostFrame {
            target,
            texture: imported.texture.clone(),
            attachment,
            resolve_target,
            _msaa_texture: msaa_texture,
            size: imported.size,
            format: imported.format,
            sample_count: imported.sample_count,
            slot_index: index,
            released: imported.released.clone(),
        }
    }

    /// The Windows acquire path: a D3D11 shared-texture lease opened on the
    /// worker's D3D12 device, cached per slot and host pool generation.
    ///
    /// The host grants single-sampled R8G8B8A8/R16G16B16A16_FLOAT textures.
    /// A resource that allows render-target use is adopted directly; one
    /// that does not is rendered privately and copied into, reusing stage
    /// 1's copy-target fallback. The first acquire of a pool generation also
    /// opens the host's `produced` fence; the `consumed` fence is only ever
    /// waited on by the host's own pool.
    #[cfg(target_os = "windows")]
    fn acquire_windows(
        &mut self,
        device: &wgpu::Device,
        sample_count: u32,
        description: TargetDescription,
    ) -> AcquireOutcome {
        // SAFETY: the HAL guard lives only until the raw device is cloned.
        let Some(raw) = (unsafe { device.as_hal::<wgpu::hal::api::Dx12>() })
            .map(|hal| hal.raw_device().clone())
        else {
            return AcquireOutcome::Unsupported;
        };
        let Some(mut target) = self.targets.acquire() else {
            return AcquireOutcome::Busy;
        };
        // A rebuilt host pool hands out new textures and fences: every
        // cached import and opened fence of the old generation is stale.
        if target.pool_generation() != self.pool_generation {
            self.pool_generation = target.pool_generation();
            self.imports.clear();
            self.produced_fence = None;
        }
        let size = target.size();
        let Some(format) = texture_format(description.format) else {
            // The host granted a format the shared import has no layout for.
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        let sample_count = sample_count.max(1);
        let index = target.slot_index();
        let (texture_handle, produced_handle, fence_value) = match target.handle() {
            TargetHandle::SharedD3d12 {
                texture_handle,
                produced_fence,
                // The host's own pool gates reuse on the consumed fence, so
                // the worker never opens it.
                consumed_fence: _,
                next_fence_value,
            } => (texture_handle, produced_fence, next_fence_value),
            // A CPU-pixel lease has no shared texture to adopt.
            _ => {
                drop(target);
                return AcquireOutcome::Unsupported;
            }
        };
        if self.produced_fence.is_none() {
            match open_shared_fence(&raw, produced_handle) {
                Some(fence) => self.produced_fence = Some(fence),
                None => {
                    drop(target);
                    return AcquireOutcome::Unsupported;
                }
            }
        }
        let Some(produced) = self.produced_fence.clone() else {
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        if let Some(imported) = self.imports.get(index).and_then(Option::as_ref)
            && imported.size == size
            && imported.format == format
            && imported.sample_count == sample_count
        {
            return AcquireOutcome::Ready(Box::new(Self::frame_windows(
                target,
                index,
                imported,
                produced,
                fence_value,
            )));
        }
        let Some(resource) = open_shared_texture(&raw, texture_handle) else {
            drop(target);
            return AcquireOutcome::Unsupported;
        };
        // SAFETY: a getter on the live resource this acquire just opened.
        let resource_desc = unsafe { resource.GetDesc() };
        if resource_desc.Width != u64::from(size.width.max(1))
            || resource_desc.Height != size.height.max(1)
            || resource_desc.SampleDesc.Count != 1
        {
            // A resource that does not describe the granted target cannot be
            // rendered into with this descriptor.
            drop(target);
            return AcquireOutcome::Unsupported;
        }
        let direct = resource_desc.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0 != 0;
        let (texture, copy_target) = if direct {
            match adopt_shared_texture(
                device,
                resource,
                size,
                format,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
            ) {
                Ok(texture) => (texture, None),
                Err(error) => {
                    log::warn!("the worker cannot adopt the host's shared texture: {error}");
                    drop(target);
                    return AcquireOutcome::Unsupported;
                }
            }
        } else {
            // The driver does not expose the host's resource as a render
            // target: render privately and copy into it, the exact fallback
            // stage 1's shared pool uses.
            let private = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nsh-render host frame"),
                size: extent(size),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            match adopt_shared_texture(
                device,
                resource,
                size,
                format,
                wgpu::TextureUsages::COPY_DST,
            ) {
                Ok(shared) => (private, Some(shared)),
                Err(error) => {
                    log::warn!("the worker cannot adopt the host's shared texture: {error}");
                    drop(target);
                    return AcquireOutcome::Unsupported;
                }
            }
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let msaa =
            (sample_count > 1).then(|| multisample_target(device, size, format, sample_count));
        let imported = ImportedTarget {
            texture,
            view,
            copy_target,
            msaa,
            size,
            format,
            sample_count,
        };
        let frame = Self::frame_windows(target, index, &imported, produced, fence_value);
        if self.imports.len() <= index {
            self.imports.resize_with(index + 1, || None);
        }
        self.imports[index] = Some(imported);
        AcquireOutcome::Ready(Box::new(frame))
    }

    /// Builds one Windows frame's attachment handles from a cached import.
    #[cfg(target_os = "windows")]
    fn frame_windows(
        target: AcquiredTarget,
        index: usize,
        imported: &ImportedTarget,
        produced: ID3D12Fence,
        fence_value: u64,
    ) -> HostFrame {
        let (attachment, resolve_target, msaa_texture) = match &imported.msaa {
            Some(msaa) => (
                msaa.view.clone(),
                Some(imported.view.clone()),
                Some(msaa._texture.clone()),
            ),
            None => (imported.view.clone(), None, None),
        };
        HostFrame {
            target,
            texture: imported.texture.clone(),
            attachment,
            resolve_target,
            _msaa_texture: msaa_texture,
            size: imported.size,
            format: imported.format,
            sample_count: imported.sample_count,
            slot_index: index,
            copy_target: imported.copy_target.clone(),
            produced,
            fence_value,
        }
    }

    /// Stashes a submitted frame and registers its completion wakeup.
    ///
    /// The call is non-blocking: the GPU completion sends the flight id to
    /// the worker's completion channel and nudges it, exactly as the
    /// worker-owned pool's completion does.
    ///
    /// Windows never takes this path: the host waits on the shared
    /// `produced` fence itself, so the worker returns the lease right after
    /// signalling that fence and no completion round-trip is needed.
    #[cfg(not(target_os = "windows"))]
    pub(crate) fn submit(
        &mut self,
        queue: &wgpu::Queue,
        frame: HostFrame,
        wake: &Sender<WorkerMessage>,
    ) {
        let flight_id = self.next_flight_id;
        self.next_flight_id = self.next_flight_id.wrapping_add(1);
        self.in_flight.insert(
            flight_id,
            InFlightTarget {
                target: frame.target,
                _texture_keepalive: frame.texture,
                _msaa_keepalive: frame._msaa_texture,
                submitted_at: Instant::now(),
            },
        );
        let completed = self.completed_tx.clone();
        let wake = wake.clone();
        queue.on_submitted_work_done(move || {
            let _ = completed.send((flight_id, Instant::now(), Ok(())));
            let _ = wake.try_send(WorkerMessage::Wake);
        });
    }

    /// The next completed flight, if the GPU work finished.
    pub(crate) fn try_completed(&self) -> Option<HostCompletion> {
        self.completed.try_recv().ok()
    }

    /// Removes the in-flight frame `flight_id` and hands back its lease.
    pub(crate) fn take(&mut self, flight_id: u64) -> Option<InFlightTarget> {
        self.in_flight.remove(&flight_id)
    }
}

/// The `wgpu` texture format an IOSurface-importable frame format names.
#[cfg(target_vendor = "apple")]
fn texture_format(format: FrameFormat) -> Option<wgpu::TextureFormat> {
    match format {
        FrameFormat::Bgra8 => Some(wgpu::TextureFormat::Bgra8Unorm),
        FrameFormat::Rgba16Float => Some(wgpu::TextureFormat::Rgba16Float),
        // The macOS pool grants Core Animation's native formats; a bare
        // RGBA surface is not one of them.
        _ => None,
    }
}

/// The `wgpu` texture format a Windows host target names.
#[cfg(target_os = "windows")]
fn texture_format(format: FrameFormat) -> Option<wgpu::TextureFormat> {
    match format {
        FrameFormat::Rgba8 => Some(wgpu::TextureFormat::Rgba8Unorm),
        FrameFormat::Rgba16Float => Some(wgpu::TextureFormat::Rgba16Float),
        // The Windows host grants RGBA8/RGBA16F only.
        _ => None,
    }
}

/// The `wgpu` texture format a Linux host target names.
#[cfg(target_os = "linux")]
fn texture_format(format: FrameFormat) -> Option<wgpu::TextureFormat> {
    match format {
        FrameFormat::Rgba8 => Some(wgpu::TextureFormat::Rgba8Unorm),
        FrameFormat::Bgra8 => Some(wgpu::TextureFormat::Bgra8Unorm),
        // Linux DMA-BUF host targets are SDR RGBA8/BGRA8 only.
        _ => None,
    }
}

/// Imports the DMA-BUF behind an acquired host target into a `wgpu::Texture`.
///
/// The FD is borrowed from the lease, so a duplicate is made before
/// `vkAllocateMemory`; a successful import transfers that duplicate to
/// Vulkan, and a failed one closes it explicitly. Returns the texture and its
/// external-release flag.
#[cfg(target_os = "linux")]
fn import_dmabuf_target(
    device: &wgpu::Device,
    target: &mut AcquiredTarget,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
) -> Option<(wgpu::Texture, Arc<AtomicBool>)> {
    // SAFETY: the HAL guard lives while the image and texture are created on
    // this Vulkan device.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }?;
    if !crate::present::dmabuf::dma_buf_supported(&hal) {
        log::debug!("nsh-render-wgpu: the Vulkan device cannot import DMA-BUF external memory");
        return None;
    }
    let (first_fd, plane_layouts, modifier, plane_count) = {
        let handle = target.handle();
        let TargetHandle::DmaBuf {
            planes,
            plane_count,
            modifier,
        } = handle
        else {
            return None;
        };
        if plane_count == 0 || plane_count > 4 || plane_count > planes.len() {
            return None;
        }
        let mut layouts = Vec::with_capacity(plane_count);
        let mut first_plane = None;
        let mut first_stat = None;
        for (index, slot) in planes.iter().take(plane_count).enumerate() {
            let plane = (*slot)?;
            if index == 0 {
                let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
                // SAFETY: `plane.fd` is a live descriptor and `stat` is a
                // valid output buffer for fstat.
                if unsafe { libc::fstat(plane.fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
                    return None;
                }
                // SAFETY: fstat succeeded, so `stat` is initialised.
                first_stat = Some(unsafe { stat.assume_init() });
                first_plane = Some(plane.fd);
            } else if plane_count > 1 {
                let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
                // SAFETY: `plane.fd` is a live descriptor and `stat` is a
                // valid output buffer for fstat.
                if unsafe { libc::fstat(plane.fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
                    return None;
                }
                // SAFETY: fstat succeeded, so `stat` is initialised.
                let stat = unsafe { stat.assume_init() };
                let first = first_stat.as_ref()?;
                if stat.st_dev != first.st_dev || stat.st_ino != first.st_ino {
                    log::debug!(
                        "nsh-render-wgpu: host target plane {index} is a disjoint DMA-BUF; \
                         disjoint multi-plane imports are not supported"
                    );
                    return None;
                }
            }
            layouts.push((plane.offset, plane.stride));
        }
        (first_plane?, layouts, modifier, plane_count)
    };
    let owned_fd = first_fd.try_clone_to_owned().ok()?;
    let vk_format = match format {
        wgpu::TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        wgpu::TextureFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
        _ => return None,
    };
    let raw_device = hal.raw_device();
    let instance = hal.shared_instance().raw_instance();
    let physical_device = hal.raw_physical_device();
    let extent = vk::Extent3D {
        width: size.width,
        height: size.height,
        depth: 1,
    };
    let modifier_enabled = hal
        .enabled_device_extensions()
        .contains(&ash::ext::image_drm_format_modifier::NAME);
    if modifier != 0 && !modifier_enabled {
        log::debug!(
            "nsh-render-wgpu: host target modifier {modifier:#x} cannot be imported without \
             VK_EXT_image_drm_format_modifier"
        );
        return None;
    }
    if !crate::present::dmabuf::import_format_supported(
        instance,
        physical_device,
        vk_format,
        modifier,
        plane_count,
        extent,
        modifier_enabled,
    ) {
        log::debug!(
            "nsh-render-wgpu: the Vulkan device cannot import format {vk_format:?} with modifier \
             {modifier:#x} and {plane_count} plane(s)"
        );
        return None;
    }
    let image = if modifier_enabled {
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let layouts: Vec<vk::SubresourceLayout> = plane_layouts
            .iter()
            .map(|&(offset, stride)| {
                vk::SubresourceLayout::default()
                    .offset(u64::from(offset))
                    .row_pitch(u64::from(stride))
            })
            .collect();
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external)
            .push_next(&mut explicit);
        // SAFETY: every chained structure is fully initialised and the
        // explicit plane layouts outlive the call.
        match unsafe { raw_device.create_image(&info, None) } {
            Ok(image) => image,
            Err(error) => {
                log::debug!("nsh-render-wgpu: cannot create an imported modifier image: {error}");
                return None;
            }
        }
    } else {
        if plane_count != 1 {
            return None;
        }
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::LINEAR)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external);
        // SAFETY: the create info names a linear DMA-BUF external image and
        // every referenced structure is fully initialised.
        let image = match unsafe { raw_device.create_image(&info, None) } {
            Ok(image) => image,
            Err(error) => {
                log::debug!("nsh-render-wgpu: cannot create an imported linear image: {error}");
                return None;
            }
        };
        // A linear Vulkan image implies a row pitch: reject a host plane
        // whose stride or offset the driver cannot represent.
        let subresource = vk::ImageSubresource {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            array_layer: 0,
        };
        // SAFETY: `image` is a live linear color image of this device.
        let layout = unsafe { raw_device.get_image_subresource_layout(image, subresource) };
        let (offset, stride) = plane_layouts[0];
        if layout.offset != u64::from(offset) || layout.row_pitch != u64::from(stride) {
            log::debug!(
                "nsh-render-wgpu: host plane offset/stride {offset}/{stride} does not match \
                 the Vulkan linear layout {}/{}",
                layout.offset,
                layout.row_pitch
            );
            // SAFETY: the image was created here and owns no memory.
            unsafe { raw_device.destroy_image(image, None) };
            return None;
        }
        image
    };
    let requirements = unsafe { raw_device.get_image_memory_requirements(image) };
    let external_memory_fd = ash::khr::external_memory_fd::Device::new(instance, raw_device);
    let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
    // SAFETY: `owned_fd` is a live DMA-BUF descriptor and the extension is
    // enabled on this device.
    if let Err(error) = unsafe {
        external_memory_fd.get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            owned_fd.as_raw_fd(),
            &mut fd_properties,
        )
    } {
        log::debug!("nsh-render-wgpu: cannot query imported FD memory properties: {error}");
        // SAFETY: the image owns no memory yet.
        unsafe { raw_device.destroy_image(image, None) };
        return None;
    }
    let compatible = requirements.memory_type_bits & fd_properties.memory_type_bits;
    let memory_properties =
        unsafe { instance.get_physical_device_memory_properties(physical_device) };
    let Some(memory_type) = memory_type_index(&memory_properties, compatible) else {
        log::debug!("nsh-render-wgpu: no memory type accepts the imported DMA-BUF FD");
        // SAFETY: the image owns no memory yet.
        unsafe { raw_device.destroy_image(image, None) };
        return None;
    };
    let raw_fd = owned_fd.into_raw_fd();
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(raw_fd);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type)
        .push_next(&mut dedicated)
        .push_next(&mut import);
    // SAFETY: the allocation imports the duplicated DMA-BUF fd into a
    // dedicated allocation for this image. On success Vulkan owns the fd; on
    // failure the duplicate is reclaimed and closed below.
    let memory = match unsafe { raw_device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            log::debug!("nsh-render-wgpu: cannot import the host DMA-BUF FD: {error}");
            // SAFETY: a failed import leaves the duplicated fd owned here.
            let _ = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            // SAFETY: the image owns no memory.
            unsafe { raw_device.destroy_image(image, None) };
            return None;
        }
    };
    // SAFETY: the allocation satisfies the image's requirements.
    if let Err(error) = unsafe { raw_device.bind_image_memory(image, memory, 0) } {
        log::debug!("nsh-render-wgpu: cannot bind imported DMA-BUF memory: {error}");
        // SAFETY: both objects were created here and are not in use; the
        // image must be destroyed before its memory is freed.
        unsafe {
            raw_device.destroy_image(image, None);
            raw_device.free_memory(memory, None);
        }
        return None;
    }
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("nsh-render host DMA-BUF target"),
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUses::COLOR_TARGET,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    };
    let cleanup_device = raw_device.clone();
    let drop_callback: wgpu::hal::DropCallback = Box::new(move || {
        // SAFETY: the image and memory were created by this device and the
        // callback runs once when wgpu is done with them.
        unsafe {
            cleanup_device.destroy_image(image, None);
            cleanup_device.free_memory(memory, None);
        }
    });
    // SAFETY: the descriptor matches the created image; the drop callback
    // owns its destruction.
    let hal_texture = unsafe {
        hal.texture_from_raw(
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
                label: Some("nsh-render host DMA-BUF target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        )
    };
    let internal_error = pollster::block_on(internal_scope.pop());
    let out_of_memory_error = pollster::block_on(out_of_memory_scope.pop());
    let validation_error = pollster::block_on(validation_scope.pop());
    if let Some(error) = validation_error.or(out_of_memory_error).or(internal_error) {
        log::debug!("nsh-render-wgpu: wgpu rejected the host DMA-BUF texture: {error}");
        return None;
    }
    Some((texture, Arc::new(AtomicBool::new(false))))
}

/// Prefers a device-local Vulkan memory type among `bits`.
#[cfg(target_os = "linux")]
fn memory_type_index(properties: &vk::PhysicalDeviceMemoryProperties, bits: u32) -> Option<u32> {
    properties
        .memory_types_as_slice()
        .iter()
        .enumerate()
        .filter(|(index, _)| bits & (1u32 << index) != 0)
        .min_by_key(|(_, memory)| {
            !memory
                .property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
        .map(|(index, _)| index as u32)
}

/// The physical extent of `size`, at least one texel.
#[cfg(target_os = "windows")]
fn extent(size: PhysicalSize) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: size.width.max(1),
        height: size.height.max(1),
        depth_or_array_layers: 1,
    }
}

/// Opens one NT texture handle the host's lease borrows.
///
/// `OpenSharedHandle` adds a COM reference to the shared resource; it does
/// not take ownership of the NT handle, which the host's pool owns and
/// closes once in its own `Drop`.
#[cfg(target_os = "windows")]
fn open_shared_texture(
    device: &ID3D12Device,
    handle: *mut std::ffi::c_void,
) -> Option<ID3D12Resource> {
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: `handle` is live for the acquired target's lifetime on the
    // adapter both devices share; a failed open consumes nothing.
    unsafe { device.OpenSharedHandle(HANDLE(handle), &mut resource) }.ok()?;
    resource
}

/// Opens one NT fence handle the host's lease borrows, once per generation.
#[cfg(target_os = "windows")]
fn open_shared_fence(device: &ID3D12Device, handle: *mut std::ffi::c_void) -> Option<ID3D12Fence> {
    let mut fence: Option<ID3D12Fence> = None;
    // SAFETY: as `open_shared_texture`; the host's pool owns the handle.
    unsafe { device.OpenSharedHandle(HANDLE(handle), &mut fence) }.ok()?;
    fence
}
