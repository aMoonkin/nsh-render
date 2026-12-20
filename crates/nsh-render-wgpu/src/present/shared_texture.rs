//! The Windows shared-texture pool: D3D12 textures created as shared
//! committed resources, adopted by wgpu, and opened by the host's D3D11
//! device through their NT handles.
//!
//! wgpu cannot export a texture it created, so a shareable one is made on the
//! raw D3D12 device with `D3D12_HEAP_FLAG_SHARED`, its NT handle exported, and
//! the resource adopted back into wgpu with `create_texture_from_hal` — the
//! sequence `spike/d3d11-d3d12-shared` established. The host's D3D11/Direct2D
//! device opens the handles and draws the texture directly, so a frame reaches
//! the screen with no CPU copy.
//!
//! Two shared fences order a frame between the devices. The worker signals
//! `produced` once a frame's writes are submitted, and the host waits for it
//! before drawing that frame; the host signals `consumed` when the frame leaves
//! the screen, and the worker renders into a slot only after `consumed` passed
//! the frame that last filled it — the Windows counterpart of the Apple
//! presenter's `IOSurfaceIsInUse` check.
//!
//! The host reports back through the pool's [`Handshake`]: a pool it cannot
//! open (its device sits on another adapter, or was replaced mid-flight) tells
//! the worker to rebuild — once more as a shared pool, or as the portable CPU
//! readback the fallback needs.

/// What the host told the worker about one shared pool.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handshake {
    /// No shared frame reached the presenter yet.
    Pending,
    /// The host opened the textures and fences: frames flow.
    Accepted,
    /// The host could not open this pool, but a fresh one may work — its own
    /// device was replaced mid-flight.
    Retry,
    /// The host can never open a pool like this (another adapter, no shared
    /// handles): present through CPU readback instead.
    Unsupported,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl Handshake {
    /// The byte the pool's atomic state holds.
    fn code(self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::Accepted => 1,
            Self::Retry => 2,
            Self::Unsupported => 3,
        }
    }

    /// The state a byte names (`Pending` for an unknown one).
    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Accepted,
            2 => Self::Retry,
            3 => Self::Unsupported,
            _ => Self::Pending,
        }
    }
}

/// Whether the slot that last carried the `produced` value `delivered` may be
/// rendered into again: only once the host's `consumed` fence passed it. A slot
/// that never held a frame (0) has nothing to wait for.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn slot_reusable(delivered: u64, consumed: u64) -> bool {
    delivered == 0 || consumed >= delivered
}

#[cfg(target_os = "windows")]
pub use platform::SharedTexturePool;
#[cfg(target_os = "windows")]
pub(crate) use platform::adopt_shared_texture;
#[cfg(target_os = "windows")]
pub(crate) use platform::slots;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_handshake_survives_its_atomic_code() {
        for state in [
            Handshake::Pending,
            Handshake::Accepted,
            Handshake::Retry,
            Handshake::Unsupported,
        ] {
            assert_eq!(Handshake::from_code(state.code()), state);
        }
        assert_eq!(Handshake::from_code(9), Handshake::Pending);
    }

    #[test]
    fn a_slot_returns_only_after_the_host_consumed_it() {
        assert!(
            slot_reusable(0, 0),
            "a slot that never held a frame is free"
        );
        assert!(
            !slot_reusable(4, 3),
            "the host still shows the slot's last frame"
        );
        assert!(slot_reusable(4, 4), "the fence reached the frame's value");
        assert!(slot_reusable(4, 7), "a later fence value is already past");
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::{
        mem,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU8, AtomicU64, Ordering},
        },
    };

    use nsh_render_core::{AdapterLuid, FrameFormat, PhysicalSize, SharedHandles, TexturePool};
    use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_FENCE_FLAG_SHARED, D3D12_HEAP_FLAG_SHARED,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_MEMORY_POOL_UNKNOWN,
        D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
        D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATE_COMMON,
        D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12CommandQueue, ID3D12Device, ID3D12DeviceChild,
        ID3D12Fence, ID3D12Resource,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
    };
    use windows::core::{Interface, PCWSTR};

    use super::{Handshake, slot_reusable};
    use crate::capabilities::TargetCapabilities;
    use crate::present::{TargetBacking, TargetSlot};

    /// The resource flags a shared target is tried with, in order: a shared
    /// render target, the same with simultaneous access (some drivers refuse
    /// the former on a shared heap), then no flags at all — which cannot be
    /// rendered into, so the frame is rendered privately and copied into the
    /// shared texture.
    const LADDER: [(D3D12_RESOURCE_FLAGS, &str); 3] = [
        (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, "render target"),
        (
            D3D12_RESOURCE_FLAGS(
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0
                    | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0,
            ),
            "render target with simultaneous access",
        ),
        (D3D12_RESOURCE_FLAG_NONE, "copy destination"),
    ];

    /// Closes one NT handle, if it is one.
    ///
    /// SAFETY: `handle` must be a live handle this component owns and nobody
    /// has closed yet.
    unsafe fn close(handle: HANDLE) {
        if !handle.is_invalid() {
            let _ = unsafe { CloseHandle(handle) };
        }
    }

    /// One worker's shared textures, fences and the handshake with the host.
    ///
    /// Lives behind an `Arc` shared by the worker's slots and the frames it
    /// delivers, so the presenter opens the pool on its own device and reports
    /// back through the handshake.
    pub struct SharedTexturePool {
        adapter_luid: AdapterLuid,
        size: PhysicalSize,
        /// The wgpu format the pool's textures carry (RGBA8 for SDR,
        /// RGBA16Float for HDR).
        format: wgpu::TextureFormat,
        /// The handles to open on the host, taken once.
        handles: Mutex<Option<SharedHandles>>,
        /// The [`Handshake`], as an atomic byte.
        handshake: AtomicU8,
        /// The D3D12 queue wgpu renders on: signalling a frame's fence value
        /// and waiting on the host's one are queue operations, so their order
        /// follows the frame's own submission.
        queue: ID3D12CommandQueue,
        /// Signaled by the worker once a frame's writes are submitted; the
        /// host waits for it before drawing that frame.
        produced: ID3D12Fence,
        /// Signaled by the host once a frame leaves the screen; the worker
        /// waits for it before reusing the slot.
        consumed: ID3D12Fence,
        /// The `produced` value each slot's last frame carried (0: never
        /// used); one per slot of a pool whose depth the application chose.
        slot_values: Vec<AtomicU64>,
        /// The next value to signal on `produced`.
        next_value: AtomicU64,
    }

    impl SharedTexturePool {
        /// The adapter both devices must sit on for the handles to open.
        pub fn adapter_luid(&self) -> AdapterLuid {
            self.adapter_luid
        }

        /// The pool's physical extent.
        pub fn size(&self) -> PhysicalSize {
            self.size
        }

        /// The texel format the pool's textures carry.
        pub fn frame_format(&self) -> FrameFormat {
            match self.format {
                wgpu::TextureFormat::Rgba16Float => FrameFormat::Rgba16Float,
                _ => FrameFormat::Rgba8,
            }
        }

        /// The handles to open on the host's device, or `None` when they were
        /// taken already: a pool is opened once.
        pub fn take_handles(&self) -> Option<SharedHandles> {
            self.handles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        }

        /// Reports that the host opened the pool: its frames reach the screen
        /// without a CPU copy.
        pub fn mark_accepted(&self) {
            self.handshake
                .store(Handshake::Accepted.code(), Ordering::Release);
        }

        /// Reports that the host could not open the pool: `retry` asks for a
        /// rebuilt pool (its device was in flux); otherwise the worker falls
        /// back to CPU readback for the rest of this generation.
        pub fn reject(&self, retry: bool) {
            let state = if retry {
                Handshake::Retry
            } else {
                Handshake::Unsupported
            };
            self.handshake.store(state.code(), Ordering::Release);
        }

        /// What the host said about this pool.
        pub(crate) fn handshake(&self) -> Handshake {
            Handshake::from_code(self.handshake.load(Ordering::Acquire))
        }

        /// The value the next submitted frame signals.
        pub(crate) fn next_value(&self) -> u64 {
            self.next_value.fetch_add(1, Ordering::Relaxed)
        }

        /// Records the value the frame in `slot` carries.
        pub(crate) fn set_slot_value(&self, slot: usize, value: u64) {
            if let Some(slot) = self.slot_values.get(slot) {
                slot.store(value, Ordering::Release);
            }
        }

        /// The value the last frame in `slot` carried.
        pub(crate) fn slot_value(&self, slot: usize) -> u64 {
            self.slot_values
                .get(slot)
                .map_or(0, |value| value.load(Ordering::Acquire))
        }

        /// Whether `slot` may be rendered into again: its last frame left the
        /// host's screen.
        pub(crate) fn slot_free(&self, slot: usize) -> bool {
            slot_reusable(self.slot_value(slot), self.consumed_completed())
        }

        /// Signals the frame's writes on the worker's queue.
        pub(crate) fn signal_produced(&self, value: u64) -> Result<(), String> {
            // SAFETY: the live queue and fence the worker renders with, and
            // this pool's own fence value.
            unsafe { self.queue.Signal(&self.produced, value) }.map_err(|error| error.to_string())
        }

        /// Waits on the worker's queue until the host consumed the frame the
        /// slot carried, so the next render cannot overwrite a shown frame.
        pub(crate) fn wait_consumed(&self, slot: usize) -> Result<(), String> {
            let value = self.slot_value(slot);
            if value == 0 {
                return Ok(());
            }
            // SAFETY: as `signal_produced`. A queue wait is a GPU-side wait:
            // it never blocks the worker thread.
            unsafe { self.queue.Wait(&self.consumed, value) }.map_err(|error| error.to_string())
        }

        /// The last `consumed` value the host's device reached.
        fn consumed_completed(&self) -> u64 {
            // SAFETY: a query on the live fence.
            unsafe { self.consumed.GetCompletedValue() }
        }
    }

    impl TexturePool for SharedTexturePool {
        fn adapter_luid(&self) -> AdapterLuid {
            SharedTexturePool::adapter_luid(self)
        }

        fn size(&self) -> PhysicalSize {
            SharedTexturePool::size(self)
        }

        fn format(&self) -> FrameFormat {
            SharedTexturePool::frame_format(self)
        }

        fn take_handles(&self) -> Option<SharedHandles> {
            SharedTexturePool::take_handles(self)
        }

        fn mark_accepted(&self) {
            SharedTexturePool::mark_accepted(self);
        }

        fn reject(&self, retry: bool) {
            SharedTexturePool::reject(self, retry);
        }
    }

    /// Builds `slots` shared targets for `size`, or `None` when this device
    /// cannot share a target (another format or sample count, or a driver
    /// that refuses a shareable render target at every rung).
    pub(crate) fn slots(
        device: &wgpu::Device,
        size: PhysicalSize,
        capabilities: &TargetCapabilities,
        slots: usize,
    ) -> Option<Vec<TargetSlot>> {
        // The presentable shared texture is always single-sampled; a
        // multisampled pass resolves into it from the pool's attachment.
        let format = capabilities.format;
        if dxgi_format(format).is_none() {
            log::debug!("shared texture pool skipped: unsupported {format:?}");
            return None;
        }
        // SAFETY: the device outlives the borrow, and the hal context is
        // dropped before the raw objects it lent are used.
        let (d3d12, queue) = unsafe {
            let hal = device.as_hal::<wgpu::hal::api::Dx12>()?;
            let d3d12: ID3D12Device = hal.raw_device().clone();
            let queue: ID3D12CommandQueue = hal.raw_queue().clone();
            (d3d12, queue)
        };
        // SAFETY: a query on the live device.
        let luid = unsafe { d3d12.GetAdapterLuid() };
        let adapter_luid = AdapterLuid::new(luid.HighPart as u32, luid.LowPart);
        let (produced, produced_handle) = create_shared_fence(&d3d12)?;
        let (consumed, consumed_handle) = match create_shared_fence(&d3d12) {
            Some(fence) => fence,
            None => {
                // SAFETY: the first fence's handle was exported here and no
                // pool owns it.
                unsafe { close(produced_handle) };
                return None;
            }
        };
        for (flags, description) in LADDER {
            let mut textures = match rung(device, &d3d12, size, format, flags, slots) {
                Ok(textures) => textures,
                Err(error) => {
                    log::debug!("shared texture rung ({description}) failed: {error}");
                    continue;
                }
            };
            let mut handles = vec![HANDLE(std::ptr::null_mut()); slots];
            for (index, texture) in textures.iter_mut().enumerate() {
                handles[index] = mem::replace(&mut texture.handle, HANDLE(std::ptr::null_mut()));
            }
            let pool = Arc::new(SharedTexturePool {
                adapter_luid,
                size,
                format,
                handles: Mutex::new(Some(SharedHandles::from_handles(
                    handles.into_iter().map(|handle| handle.0).collect(),
                    produced_handle.0,
                    consumed_handle.0,
                ))),
                handshake: AtomicU8::new(Handshake::Pending.code()),
                queue,
                produced,
                consumed,
                slot_values: (0..slots).map(|_| AtomicU64::new(0)).collect(),
                next_value: AtomicU64::new(1),
            });
            log::debug!("shared texture pool built as a {description}");
            return Some(
                textures
                    .into_iter()
                    .enumerate()
                    .map(|(index, texture)| TargetSlot {
                        texture: texture.target,
                        view: texture.view,
                        msaa: None,
                        size,
                        in_flight: false,
                        direct_presented: false,
                        backing: TargetBacking::SharedTexture {
                            pool: pool.clone(),
                            slot: index,
                            copy_target: texture.copy_target,
                        },
                        submitted_at: None,
                        presented_at: None,
                        presenter_held: Default::default(),
                    })
                    .collect(),
            );
        }
        // SAFETY: no pool took the fences' handles (the successful path above
        // returns with them), so they would leak otherwise.
        unsafe {
            close(produced_handle);
            close(consumed_handle);
        }
        None
    }

    /// One rung's texture: what the worker renders into, the NT handle of the
    /// shared allocation, and — when the shared resource cannot be a render
    /// target — the shared texture the frame is copied into.
    struct RungTexture {
        target: wgpu::Texture,
        view: wgpu::TextureView,
        handle: HANDLE,
        copy_target: Option<wgpu::Texture>,
    }

    /// Creates the `slots` textures of one rung, or the reason it cannot
    /// work.
    fn rung(
        device: &wgpu::Device,
        d3d12: &ID3D12Device,
        size: PhysicalSize,
        format: wgpu::TextureFormat,
        flags: D3D12_RESOURCE_FLAGS,
        slots: usize,
    ) -> Result<Vec<RungTexture>, String> {
        let direct = flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
        let mut textures = Vec::with_capacity(slots);
        let mut handles = Handles::default();
        for _ in 0..slots {
            let (shared, handle) = shared_texture(
                d3d12,
                size,
                format,
                flags,
                if direct {
                    "render target"
                } else {
                    "copy destination"
                },
            )?;
            handles.0.push(handle);
            let (target, view, copy_target) = if direct {
                // The host shows the shared texture itself; the worker
                // renders into it directly and copies nothing out of it.
                let texture = adopt_shared_texture(
                    device,
                    shared,
                    size,
                    format,
                    wgpu::TextureUsages::RENDER_ATTACHMENT,
                )?;
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                (texture, view, None)
            } else {
                let private = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("nsh-render shared frame"),
                    size: extent(size),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                let view = private.create_view(&wgpu::TextureViewDescriptor::default());
                // The shared target is only ever a copy destination; the
                // private render texture above is the copy source.
                let shared = adopt_shared_texture(
                    device,
                    shared,
                    size,
                    format,
                    wgpu::TextureUsages::COPY_DST,
                )?;
                (private, view, Some(shared))
            };
            textures.push((target, view, copy_target));
        }
        let handles = handles.take();
        Ok(textures
            .into_iter()
            .zip(handles)
            .map(|((target, view, copy_target), handle)| RungTexture {
                target,
                view,
                handle,
                copy_target,
            })
            .collect())
    }

    /// The NT handles of a rung being built: closed if any step fails, and
    /// moved out on success.
    #[derive(Default)]
    struct Handles(Vec<HANDLE>);

    impl Handles {
        fn take(&mut self) -> Vec<HANDLE> {
            mem::take(&mut self.0)
        }
    }

    impl Drop for Handles {
        fn drop(&mut self) {
            for handle in self.0.drain(..) {
                // SAFETY: the rung created the handle and nothing else owns it
                // (a successful rung moved them out).
                unsafe { close(handle) };
            }
        }
    }

    /// The DXGI format a shared target of `format` is created in, or `None`
    /// when the format cannot be shared with the host's D2D device.
    fn dxgi_format(format: wgpu::TextureFormat) -> Option<DXGI_FORMAT> {
        match format {
            wgpu::TextureFormat::Rgba8Unorm => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
            wgpu::TextureFormat::Rgba16Float => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
            _ => None,
        }
    }

    /// The physical extent of `size`, at least one texel (a pooled target is
    /// never zero-sized).
    fn extent(size: PhysicalSize) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: size.width.max(1),
            height: size.height.max(1),
            depth_or_array_layers: 1,
        }
    }

    /// Creates one shareable RGBA8 texture on the raw device and exports its
    /// NT handle. The resource starts in the COMMON state, which is what
    /// cross-device sharing and `texture_from_raw` expect.
    fn shared_texture(
        device: &ID3D12Device,
        size: PhysicalSize,
        format: wgpu::TextureFormat,
        flags: D3D12_RESOURCE_FLAGS,
        description: &str,
    ) -> Result<(ID3D12Resource, HANDLE), String> {
        let extent = extent(size);
        let format = dxgi_format(format).ok_or_else(|| format!("{description}: no DXGI format"))?;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(extent.width),
            Height: extent.height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: a plain committed-resource creation on the live device.
        unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
        }
        .map_err(|error| format!("{description}: {error}"))?;
        let Some(resource) = resource else {
            return Err(format!("{description}: no resource"));
        };
        let child: ID3D12DeviceChild = resource
            .cast()
            .map_err(|error| format!("{description}: {error}"))?;
        // SAFETY: a live resource of the shared heap this device made; no
        // name and default access, so the handle carries every right.
        let handle =
            unsafe { device.CreateSharedHandle(&child, None, GENERIC_ALL.0, PCWSTR::null()) }
                .map_err(|error| format!("{description}: {error}"))?;
        Ok((resource, handle))
    }

    /// Creates a shareable fence (starting at 0) and exports its NT handle.
    fn create_shared_fence(device: &ID3D12Device) -> Option<(ID3D12Fence, HANDLE)> {
        // SAFETY: a plain fence creation on the live device.
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_SHARED) }.ok()?;
        let child: ID3D12DeviceChild = fence.cast().ok()?;
        // SAFETY: a live fence of the shared kind, created by this device.
        let handle =
            unsafe { device.CreateSharedHandle(&child, None, GENERIC_ALL.0, PCWSTR::null()) }
                .ok()?;
        Some((fence, handle))
    }

    /// Adopts one raw shared resource as a wgpu texture whose descriptor
    /// matches it exactly.
    ///
    /// Shared by both stage 1 (`slots`, whose resources it creates itself)
    /// and stage 2 (`present::host`, whose resources the Windows host
    /// exports): the D3D11 → D3D12 NT-handle handshake and the
    /// `texture_from_raw` adoption are one sequence, never two copies of it.
    pub(crate) fn adopt_shared_texture(
        device: &wgpu::Device,
        shared: ID3D12Resource,
        size: PhysicalSize,
        format: wgpu::TextureFormat,
        usage: wgpu::TextureUsages,
    ) -> Result<wgpu::Texture, String> {
        let descriptor = wgpu::TextureDescriptor {
            label: Some("nsh-render shared target"),
            size: extent(size),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        };
        // SAFETY: `shared` is the raw D3D12 resource this descriptor describes
        // exactly (one mip, one sample, 2D) in the COMMON state, and the
        // adopted texture takes the resource over.
        let hal = unsafe {
            wgpu::hal::dx12::Device::texture_from_raw(
                shared,
                format,
                wgpu::TextureDimension::D2,
                descriptor.size,
                1,
                1,
            )
        };
        // SAFETY: `hal` was made by this very device with a matching
        // descriptor. wgpu panics on a mismatch instead of returning an error,
        // so a driver that refuses the adoption is caught here and turned into
        // the readback fallback rather than a crash.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            device.create_texture_from_hal::<wgpu::hal::api::Dx12>(hal, &descriptor)
        }))
        .map_err(|_| "wgpu refused the shared texture".to_string())
    }
}
