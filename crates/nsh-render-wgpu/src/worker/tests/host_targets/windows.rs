use std::sync::atomic::{AtomicU64, Ordering};

use ::windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use ::windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use ::windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11Device5, ID3D11Fence, ID3D11Texture2D,
};
use ::windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use ::windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIResource1,
};
use ::windows::core::{Interface, PCWSTR};
use nsh_render_core::{
    AcquiredTarget, AdapterLuid, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
    TargetCompletion, TargetDescription, TargetHandle, TargetLease, Targets,
};

use super::*;
use crate::worker::tests::support::wait_for_at_most;

/// The NT-handle access rights the mock exports its textures with.
const TEXTURE_ACCESS: u32 = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;

/// One frame submitted back to the mock.
#[derive(Clone, Copy, Debug)]
struct Submission {
    generation: u64,
    size: PhysicalSize,
    source_generation: u64,
    sync: SubmittedSync,
}

/// A generation's textures and their NT handles.
struct MockGeneration {
    generation: u64,
    size: PhysicalSize,
    textures: Vec<ID3D11Texture2D>,
    handles: Vec<HANDLE>,
    borrowed: Vec<bool>,
}

/// The state shared by the mock pool and every lease it hands out.
struct MockInner {
    device: ID3D11Device,
    produced: ID3D11Fence,
    produced_handle: HANDLE,
    _consumed: ID3D11Fence,
    consumed_handle: HANDLE,
    generation: Mutex<MockGeneration>,
    description: Mutex<TargetDescription>,
    /// Handles of replaced generations, kept open until the mock drops
    /// so an in-flight lease can still complete its open.
    retired: Mutex<Vec<HANDLE>>,
    /// Outstanding leases per host pool generation.
    leased: Mutex<std::collections::HashMap<u64, usize>>,
    submissions: Mutex<Vec<Submission>>,
    blocked: AtomicBool,
    acquired: AtomicUsize,
    next_value: AtomicU64,
}

// SAFETY: the mock carries only process-wide NT handles, free-threaded
// D3D11 fences/textures and synchronised state; `Targets` requires
// `Send + Sync` so the worker thread can hold the pool.
unsafe impl Send for MockInner {}
// SAFETY: as above; shared access only reads handles and locked state.
unsafe impl Sync for MockInner {}

impl Drop for MockInner {
    fn drop(&mut self) {
        // SAFETY: the mock owns every handle; each is closed once here.
        unsafe {
            for handle in lock(&self.retired).drain(..) {
                let _ = CloseHandle(handle);
            }
            {
                let generation = lock(&self.generation);
                for handle in &generation.handles {
                    let _ = CloseHandle(*handle);
                }
            }
            let _ = CloseHandle(self.produced_handle);
            let _ = CloseHandle(self.consumed_handle);
        }
    }
}

/// A host-owned D3D11 shared-texture pool, as a presenter exposes it
/// through [`Targets`].
struct MockTargets {
    inner: Arc<MockInner>,
}

impl MockTargets {
    /// A pool at `size` granting `slot_count` slots, on a live D3D11
    /// device (hardware first, WARP as the fallback). `None` where no
    /// D3D11 device exists.
    fn new(size: PhysicalSize, slot_count: usize) -> Option<Self> {
        let device = d3d11_device()?;
        let d3d5: ID3D11Device5 = device.cast().ok()?;
        let mut produced_out: Option<ID3D11Fence> = None;
        // SAFETY: plain shared-fence creation on the live device.
        unsafe { d3d5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut produced_out) }.ok()?;
        let produced = produced_out?;
        // SAFETY: a live shared fence; every right and no name.
        let produced_handle =
            unsafe { produced.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }.ok()?;
        let mut consumed_out: Option<ID3D11Fence> = None;
        // SAFETY: as above.
        unsafe { d3d5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut consumed_out) }.ok()?;
        let consumed = consumed_out?;
        let consumed_handle =
            unsafe { consumed.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }.ok()?;

        let (textures, handles) = build_textures(&device, size, slot_count)?;
        let description = TargetDescription::new(
            1,
            size,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            1,
            slot_count,
        );
        Some(Self {
            inner: Arc::new(MockInner {
                device,
                produced,
                produced_handle,
                _consumed: consumed,
                consumed_handle,
                generation: Mutex::new(MockGeneration {
                    generation: 1,
                    size,
                    textures,
                    handles,
                    borrowed: vec![false; slot_count],
                }),
                description: Mutex::new(description),
                retired: Mutex::new(Vec::new()),
                leased: Mutex::new(std::collections::HashMap::new()),
                submissions: Mutex::new(Vec::new()),
                blocked: AtomicBool::new(false),
                acquired: AtomicUsize::new(0),
                next_value: AtomicU64::new(1),
            }),
        })
    }

    /// The adapter both devices must share.
    fn adapter_luid(&self) -> AdapterLuid {
        // SAFETY: COM calls on the live device and adapter.
        let dxgi: IDXGIDevice = self.inner.device.cast().expect("a DXGI device");
        let adapter = unsafe { dxgi.GetAdapter() }.expect("an adapter");
        let desc = unsafe { adapter.GetDesc() }.expect("an adapter description");
        AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart)
    }

    /// Rebuilds the pool at `size`, bumping its generation.
    fn resize(&self, size: PhysicalSize) {
        let count = lock(&self.inner.description).slot_count;
        let Some((textures, handles)) = build_textures(&self.inner.device, size, count) else {
            return;
        };
        let mut generation = lock(&self.inner.generation);
        let next = generation.generation + 1;
        let old_handles = std::mem::replace(&mut generation.handles, handles);
        generation.textures = textures;
        generation.borrowed = vec![false; count];
        generation.generation = next;
        generation.size = size;
        drop(generation);
        // The worker's own queue orders the next open after its last
        // submission; keeping the handles alive until `Drop` makes a
        // late open of the old generation harmless.
        lock(&self.inner.retired).extend(old_handles);
        let mut description = lock(&self.inner.description);
        description.pool_generation = next;
        description.size = size;
    }

    /// Controls whether the pool reports itself exhausted.
    fn set_blocked(&self, blocked: bool) {
        self.inner.blocked.store(blocked, Ordering::Release);
    }

    /// The frames submitted back, in order.
    fn submissions(&self) -> Vec<Submission> {
        lock(&self.inner.submissions).clone()
    }

    /// How often the worker asked for a slot.
    fn acquire_calls(&self) -> usize {
        self.inner.acquired.load(Ordering::SeqCst)
    }

    /// Whether the D3D11 `produced` fence reached `value`: the worker's
    /// D3D12 signal crossed to the host device.
    fn produced_reaches(&self, value: u64) -> bool {
        // SAFETY: a completed-value query on the live shared fence.
        unsafe { self.inner.produced.GetCompletedValue() >= value }
    }

    /// The outstanding leases of `generation`.
    fn outstanding(&self, generation: u64) -> usize {
        lock(&self.inner.leased)
            .get(&generation)
            .copied()
            .unwrap_or(0)
    }

    /// The outstanding leases of every generation.
    fn total_outstanding(&self) -> usize {
        lock(&self.inner.leased).values().copied().sum()
    }
}

impl Targets for MockTargets {
    fn description(&self) -> TargetDescription {
        *lock(&self.inner.description)
    }

    fn acquire(&self) -> Option<AcquiredTarget> {
        self.inner.acquired.fetch_add(1, Ordering::SeqCst);
        if self.inner.blocked.load(Ordering::Acquire) {
            return None;
        }
        let mut generation = lock(&self.inner.generation);
        let slot = generation.borrowed.iter().position(|borrowed| !borrowed)?;
        generation.borrowed[slot] = true;
        let number = generation.generation;
        let size = generation.size;
        let texture_handle = generation.handles[slot];
        drop(generation);
        *lock(&self.inner.leased).entry(number).or_insert(0) += 1;
        let value = self.inner.next_value.fetch_add(1, Ordering::SeqCst);
        Some(AcquiredTarget::new(
            number,
            slot,
            size,
            Box::new(MockLease {
                inner: self.inner.clone(),
                slot,
                generation: number,
                size,
                value,
                texture_handle,
            }),
        ))
    }
}

/// One slot's lease: reports the shared handles and records the frame.
struct MockLease {
    inner: Arc<MockInner>,
    slot: usize,
    generation: u64,
    size: PhysicalSize,
    value: u64,
    texture_handle: HANDLE,
}

// SAFETY: the lease carries a process-wide NT handle and shared state;
// nothing in it is thread-affine. `TargetLease` requires `Send`.
unsafe impl Send for MockLease {}

impl MockLease {
    /// Returns the slot to its own generation, if that slot still exists.
    fn finish(&self) {
        {
            let mut leased = lock(&self.inner.leased);
            if let Some(count) = leased.get_mut(&self.generation) {
                *count = count.saturating_sub(1);
            }
        }
        let mut generation = lock(&self.inner.generation);
        if generation.generation == self.generation
            && let Some(borrowed) = generation.borrowed.get_mut(self.slot)
        {
            *borrowed = false;
        }
    }
}

impl TargetLease for MockLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        TargetHandle::SharedD3d12 {
            texture_handle: self.texture_handle.0,
            produced_fence: self.inner.produced_handle.0,
            consumed_fence: self.inner.consumed_handle.0,
            next_fence_value: self.value,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        lock(&self.inner.submissions).push(Submission {
            generation: self.generation,
            size: self.size,
            source_generation: completion.source_generation,
            sync: SubmittedSync::from(&completion.sync),
        });
        self.finish();
        Ok(())
    }

    fn release(self: Box<Self>) {
        self.finish();
    }
}

/// Creates one shareable D3D11 texture per slot and exports its handle.
fn build_textures(
    device: &ID3D11Device,
    size: PhysicalSize,
    count: usize,
) -> Option<(Vec<ID3D11Texture2D>, Vec<HANDLE>)> {
    let mut textures = Vec::with_capacity(count);
    let mut handles = Vec::with_capacity(count);
    for _ in 0..count {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.max(1),
            Height: size.height.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED).0 as u32,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: a valid descriptor and an out pointer.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
        let texture = texture?;
        let resource: IDXGIResource1 = texture.cast().ok()?;
        // SAFETY: a live shared texture; read/write access, no name.
        let handle =
            unsafe { resource.CreateSharedHandle(None, TEXTURE_ACCESS, PCWSTR::null()) }.ok()?;
        textures.push(texture);
        handles.push(handle);
    }
    Some((textures, handles))
}

/// A live D3D11 device whose adapter also has a matching D3D12 wgpu adapter,
/// hardware first and WARP as the fallback.
///
/// On headless CI VMs, `D3D_DRIVER_TYPE_HARDWARE` may attach to a basic
/// display adapter that D3D12 cannot use, while both D3D11 and D3D12 can run
/// on WARP with matching LUIDs. Probing wgpu's DX12 adapters first guarantees
/// the mock host and the worker land on the same shareable adapter.
fn d3d11_device() -> Option<ID3D11Device> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let mut d3d12_luids = Vec::new();
    for adapter in pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12)) {
        if let Some(luid) = wgpu_adapter_luid(&adapter) {
            d3d12_luids.push(luid);
        }
    }
    if let Ok(fallback) =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: true,
            compatible_surface: None,
        }))
        && let Some(luid) = wgpu_adapter_luid(&fallback)
        && !d3d12_luids.contains(&luid)
    {
        d3d12_luids.push(luid);
    }

    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: a plain device creation with a valid out pointer.
        let created = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        if created.is_ok()
            && let Some(device) = device
            && d3d11_adapter_luid(&device).is_some_and(|luid| d3d12_luids.contains(&luid))
        {
            return Some(device);
        }
    }
    None
}

/// Reads the DXGI adapter LUID of a live D3D11 device.
fn d3d11_adapter_luid(device: &ID3D11Device) -> Option<AdapterLuid> {
    let dxgi: IDXGIDevice = device.cast().ok()?;
    // SAFETY: COM calls on the live DXGI device and adapter.
    let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    Some(AdapterLuid::new(
        desc.AdapterLuid.HighPart as u32,
        desc.AdapterLuid.LowPart,
    ))
}

/// Reads the DXGI adapter LUID of a D3D12 wgpu adapter.
fn wgpu_adapter_luid(adapter: &wgpu::Adapter) -> Option<AdapterLuid> {
    // SAFETY: read-only HAL query on the live adapter.
    let hal = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
    // SAFETY: COM call on the live DXGI adapter.
    let desc = unsafe { hal.raw_adapter().GetDesc1() }.ok()?;
    Some(AdapterLuid::new(
        desc.AdapterLuid.HighPart as u32,
        desc.AdapterLuid.LowPart,
    ))
}

/// Spawns one stage 2 viewport over a D3D11 shared-texture pool, pinned
/// to the mock's adapter so the worker's D3D12 device can open the
/// handles.
fn spawn_rig(
    size: PhysicalSize,
    slot_count: usize,
    sample_count: u32,
) -> Option<HostRig<MockTargets>> {
    let targets = Arc::new(MockTargets::new(size, slot_count)?);
    let mut options = test_options(sample_count);
    options.adapter = Some(targets.adapter_luid());
    Some(spawn_rig_with_targets(targets, size, options))
}

#[test]
fn windows_host_targets_render_through_shared_textures() {
    let size = PhysicalSize::new(64, 48);
    let Some(rig) = spawn_rig(size, 2, 1) else {
        return;
    };
    rig.handle.set_continuous(true);
    let mut now = 0.0;
    for _ in 0..4 {
        rig.tick(now);
        now += 1.0 / 120.0;
    }
    wait_for("three submitted host frames", || {
        rig.targets.submissions().len() >= 3
    });
    let stats = rig.wait_stats("three displayed host frames", |stats| stats.displayed >= 3);
    assert_eq!(stats.generation, 1);
    assert_eq!(stats.present_mode, PresentMode::SharedTexture);
    assert_eq!(stats.readback_bytes, 0);
    assert_eq!(stats.target, size);
    assert_eq!(
        stats.target_bytes,
        u64::from(size.width) * u64::from(size.height) * 4
    );
    assert_eq!(stats.pool_slots, 2);
    let submissions = rig.targets.submissions();
    for submission in &submissions {
        assert_eq!(submission.size, size);
        assert_eq!(submission.generation, 1);
        assert!(
            matches!(submission.sync, SubmittedSync::Fence(_)),
            "a Windows target reports the produced fence value"
        );
        assert_eq!(submission.source_generation, 1);
    }
    assert!(
        submissions.windows(2).all(|pair| {
            match (pair[0].sync, pair[1].sync) {
                (SubmittedSync::Fence(a), SubmittedSync::Fence(b)) => b > a,
                _ => false,
            }
        }),
        "each submitted frame gets a fresh produced value"
    );
    // The D3D12 signal crossed to the mock's D3D11 fence: the real
    // cross-API synchronisation, not just the worker's bookkeeping.
    let last = submissions
        .iter()
        .filter_map(|submission| match submission.sync {
            SubmittedSync::Fence(value) => Some(value),
            _ => None,
        })
        .max()
        .expect("a produced fence value");
    wait_for("the produced fence to reach the last frame", || {
        rig.targets.produced_reaches(last)
    });
    assert_eq!(
        rig.observed.frames.load(Ordering::SeqCst),
        0,
        "stage 2 presents through the host's pool, not the worker outlet"
    );
    assert!(
        rig.scene.renders.load(Ordering::SeqCst) >= 3,
        "the scene recorded the submitted frames"
    );
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    assert!(rig.targets.acquire_calls() > 0);
    rig.shutdown();
}

#[test]
fn a_multisampled_windows_host_target_resolves_into_the_shared_texture() {
    let size = PhysicalSize::new(32, 32);
    let Some(rig) = spawn_rig(size, 2, 4) else {
        return;
    };
    assert_eq!(
        rig.targets.description().sample_count,
        1,
        "a D3D11 shared-texture host pool is always single-sampled"
    );
    rig.handle.set_continuous(true);
    rig.tick(0.0);
    rig.tick(1.0 / 120.0);
    wait_for("a submitted host frame", || {
        !rig.targets.submissions().is_empty()
    });
    rig.wait_stats("the frame presented", |stats| stats.displayed >= 1);
    assert!(
        rig.errors().is_empty(),
        "the MSAA resolve must record without validation errors: {:?}",
        rig.errors()
    );
    let observations = lock(&rig.scene.observations);
    let observed = observations.last().expect("a rendered frame");
    assert_eq!(observed.size, size);
    assert_eq!(
        observed.sample_count, 4,
        "the render pass follows the worker's negotiated sample count"
    );
    assert!(
        observed.multisampled,
        "a four-sample target resolves into the single-sample shared texture"
    );
    drop(observations);
    rig.shutdown();
}

#[test]
fn an_exhausted_windows_host_pool_defers_the_tick() {
    let size = PhysicalSize::new(24, 24);
    let Some(rig) = spawn_rig(size, 2, 1) else {
        return;
    };
    rig.handle.set_continuous(true);
    let mut now = 0.0;
    rig.tick(now);
    wait_for("the first host frame", || {
        !rig.targets.submissions().is_empty()
    });

    rig.targets.set_blocked(true);
    let submitted = rig.targets.submissions().len();
    now += 1.1;
    rig.tick(now);
    now += 1.1;
    rig.tick(now);
    let stats = rig.wait_stats("a busy tick", |stats| stats.skipped_busy >= 1);
    assert!(stats.skipped_busy >= 1);
    assert_eq!(
        rig.targets.submissions().len(),
        submitted,
        "a blocked pool submits nothing"
    );

    rig.targets.set_blocked(false);
    wait_for("the owed frame after the pool frees a slot", || {
        rig.targets.submissions().len() > submitted
    });
    rig.shutdown();
}

#[test]
fn a_windows_host_pool_resize_reimports_the_new_extent() {
    let first = PhysicalSize::new(32, 24);
    let Some(rig) = spawn_rig(first, 2, 1) else {
        return;
    };
    rig.handle.set_continuous(true);
    let now = std::cell::Cell::new(0.0);
    for _ in 0..2 {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
    }
    wait_for("two frames of the first extent", || {
        rig.targets
            .submissions()
            .iter()
            .filter(|submission| submission.size == first)
            .count()
            >= 2
    });
    rig.wait_stats("two displayed frames of the first extent", |stats| {
        stats.target == first && stats.displayed >= 2
    });
    rig.handle.set_continuous(false);
    wait_for("the viewport to settle clean", || !rig.domain.needs_tick());

    let second = PhysicalSize::new(48, 36);
    rig.targets.resize(second);
    rig.handle.resize(second);
    rig.handle.set_continuous(true);
    wait_for("two frames at the new extent", || {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
        rig.targets
            .submissions()
            .iter()
            .filter(|submission| submission.size == second)
            .count()
            >= 2
    });
    let stats = rig.wait_stats("stats at the new extent", |stats| {
        stats.target == second && stats.displayed >= 3
    });
    assert_eq!(stats.pool_slots, 2);
    assert!(
        rig.targets
            .submissions()
            .iter()
            .any(|submission| submission.generation == 2),
        "the new pool generation submitted at the new extent"
    );
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    rig.shutdown();
}

#[test]
fn a_windows_resize_and_device_loss_storm_reopens_handles_without_leaking() {
    let mut size = PhysicalSize::new(32, 24);
    let Some(targets) = MockTargets::new(size, 2) else {
        return;
    };
    let targets = Arc::new(targets);
    let mut options = storm_options(1);
    options.adapter = Some(targets.adapter_luid());
    let rig = spawn_rig_with_targets(targets, size, options);
    rig.handle.set_continuous(true);
    let now = std::cell::Cell::new(0.0);

    wait_for("the first D3D12 device to render", || {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
        rig.stats().is_some_and(|stats| stats.displayed >= 1)
    });

    // Interleave host generations (each one a fresh set of D3D11 shared
    // textures) with forced D3D12 device losses, so the worker must re-open
    // the NT handles of a new extent on a fresh device every round.
    let extents = [
        PhysicalSize::new(48, 36),
        PhysicalSize::new(24, 18),
        PhysicalSize::new(40, 30),
        PhysicalSize::new(28, 20),
        PhysicalSize::new(36, 28),
    ];
    for extent in extents {
        size = extent;
        rig.targets.resize(size);
        rig.handle.resize(size);
        rig.handle.set_continuous(true);
        for _ in 0..2 {
            rig.tick(now.get());
            now.set(now.get() + 1.0 / 120.0);
        }
        // `false` means the previous loss is still recovering; the storm
        // only requires that the worker keeps rebuilding and rendering.
        let _ = rig.domain.force_device_lost();
    }

    assert!(
        rig.errors()
            .iter()
            .all(|error| error.code != "ERR_NSH_RENDER_RECOVERY_EXHAUSTED"),
        "the storm exhausted recovery: {:?}",
        rig.errors()
    );

    // Settle: a fresh device renders at the final host extent.
    wait_for_at_most(
        "a clean frame at the final host extent",
        Duration::from_secs(20),
        || {
            rig.tick(now.get());
            now.set(now.get() + 1.0 / 120.0);
            rig.targets
                .submissions()
                .iter()
                .any(|submission| submission.size == size && submission.source_generation >= 2)
        },
    );
    let stats = rig.wait_stats("stats at the final extent", |stats| {
        stats.target == size && stats.displayed >= 1 && stats.generation >= 2
    });
    assert_eq!(stats.present_mode, PresentMode::SharedTexture);
    assert_eq!(stats.readback_bytes, 0);

    // The final frame's produced value crossed the D3D12 -> D3D11 fence on
    // the recovered device, on a texture opened from the final generation.
    let last = rig
        .targets
        .submissions()
        .iter()
        .filter(|submission| submission.size == size)
        .filter_map(|submission| match submission.sync {
            SubmittedSync::Fence(value) => Some(value),
            _ => None,
        })
        .max()
        .expect("a produced fence value at the final extent");
    wait_for("the recovered device's produced fence", || {
        rig.targets.produced_reaches(last)
    });
    assert!(
        rig.scene.teardowns.load(Ordering::SeqCst) >= 1,
        "a lost generation was torn down during the storm"
    );

    rig.shutdown();
    assert_eq!(
        rig.targets.outstanding(1),
        0,
        "the first host generation drained"
    );
    assert_eq!(
        rig.targets.total_outstanding(),
        0,
        "the resize/loss storm leaked a host slot"
    );
    assert!(
        rig.targets.acquire_calls() > 0,
        "the storm acquired host slots"
    );
}
