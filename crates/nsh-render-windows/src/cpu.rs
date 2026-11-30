//! The framework's one copy for a CPU source: pixels into shared textures.
//!
//! A source that renders on the CPU cannot export a D3D12 resource of its
//! own, so the framework owns a process-level D3D12 device, three shared
//! textures and the two shared fences that order them with the window. Each
//! [`shared`] call uploads the pixels into a free texture once and returns a
//! [`SharedFrame`]; the presenter opens the pool through its NT handles and
//! draws the texture with no further copy. That upload is reported as
//! [`nsh_render_core::PresentMode::Upload`], not as a GPU readback.
//!
//! Pools are keyed by size: a view that resizes gets a fresh set of textures
//! while the host keeps drawing the previous one until the new frame arrives.

use std::mem::ManuallyDrop;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::{
    AdapterLuid, PhysicalSize, RenderError, SharedFrame, SharedHandles, TARGET_SLOTS, TexturePool,
    protocol::codes,
};
use windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC,
    D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_FENCE_FLAG_SHARED, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_MEMORY_POOL_UNKNOWN, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12CreateDevice,
    ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device, ID3D12DeviceChild,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCWSTR};

/// The process-level D3D12 device and the queue every upload runs on.
struct Device {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

static DEVICE: OnceLock<Result<Device, String>> = OnceLock::new();
static POOLS: Mutex<Vec<(PhysicalSize, Arc<Pool>)>> = Mutex::new(Vec::new());

fn device() -> Result<&'static Device, RenderError> {
    DEVICE
        .get_or_init(|| {
            let mut raw: Option<ID3D12Device> = None;
            // SAFETY: the default adapter, a feature level every D3D12 device
            // supports, and an out pointer to a local.
            unsafe {
                D3D12CreateDevice(
                    None::<&windows::core::IUnknown>,
                    D3D_FEATURE_LEVEL_11_0,
                    &mut raw,
                )
            }
            .map_err(|error| error.to_string())?;
            let device = raw.ok_or_else(|| "D3D12CreateDevice returned no device".to_owned())?;
            let desc = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            };
            // SAFETY: a direct queue on the live device.
            let queue = unsafe { device.CreateCommandQueue::<ID3D12CommandQueue>(&desc) }
                .map_err(|error| error.to_string())?;
            Ok(Device { device, queue })
        })
        .as_ref()
        .map_err(|error| {
            RenderError::new(
                codes::FEATURE_UNAVAILABLE,
                format!("no D3D12 device for CPU frame uploads: {error}"),
            )
        })
}

/// Writes tightly packed RGBA8 pixels into a shared texture and returns the
/// frame the host presents.
///
/// # Errors
///
/// When `rgba` is not exactly `width * height * 4` bytes, the device cannot
/// be created, or every upload slot is still on screen.
pub fn shared(size: PhysicalSize, rgba: &[u8]) -> Result<SharedFrame, RenderError> {
    let expected = (size.width as usize)
        .checked_mul(size.height as usize)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| RenderError::invalid("the frame extent overflows usize"))?;
    if size.is_empty() || rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "expected {expected} RGBA8 bytes for {}x{}, got {}",
            size.width,
            size.height,
            rgba.len()
        )));
    }
    let pool = pool(device()?, size)?;
    let (slot, value) = pool.upload(rgba, size)?;
    Ok(SharedFrame {
        pool,
        uploaded: true,
        slot,
        value,
        size,
    })
}

/// The pool for `size`, created on first use.
fn pool(device: &'static Device, size: PhysicalSize) -> Result<Arc<Pool>, RenderError> {
    let mut pools = POOLS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, pool)) = pools.iter().find(|(pool_size, _)| *pool_size == size) {
        return Ok(pool.clone());
    }
    let pool = Pool::new(device, size)?;
    pools.push((size, pool.clone()));
    Ok(pool)
}

/// One upload slot: the shared texture, its one-frame upload buffer and the
/// command objects the copy runs on.
struct Slot {
    texture: ID3D12Resource,
    upload: ID3D12Resource,
    /// The buffer's mapped base address, kept as an integer so the pool
    /// stays `Send + Sync`; only the upload path dereferences it.
    mapped: usize,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The `produced` value the slot's last frame carried (0: never used).
    last_value: u64,
}

/// Three shared textures, the two shared fences and the handle record the
/// presenter opens.
struct Pool {
    luid: AdapterLuid,
    size: PhysicalSize,
    handles: Mutex<Option<SharedHandles>>,
    rejected: AtomicBool,
    accepted: AtomicBool,
    queue: ID3D12CommandQueue,
    produced: ID3D12Fence,
    consumed: ID3D12Fence,
    next_value: Mutex<u64>,
    slots: Mutex<Vec<Slot>>,
}

impl Pool {
    fn new(device: &Device, size: PhysicalSize) -> Result<Arc<Self>, RenderError> {
        // SAFETY: a query on the live device.
        let luid = unsafe { device.device.GetAdapterLuid() };
        let (produced, produced_handle) = create_shared_fence(&device.device)?;
        let (consumed, consumed_handle) = create_shared_fence(&device.device)?;
        let mut slots = Vec::with_capacity(TARGET_SLOTS);
        let mut textures = Vec::with_capacity(TARGET_SLOTS);
        for _ in 0..TARGET_SLOTS {
            let (texture, handle) = create_shared_texture(&device.device, size)?;
            textures.push(handle);
            slots.push(create_slot(&device.device, size, texture)?);
        }
        let mut handles = [std::ptr::null_mut(); TARGET_SLOTS];
        for (index, handle) in textures.iter().enumerate() {
            handles[index] = handle.0;
        }
        let pool = Arc::new(Self {
            luid: AdapterLuid::new(luid.HighPart as u32, luid.LowPart),
            size,
            handles: Mutex::new(Some(SharedHandles::new(
                handles,
                produced_handle.0,
                consumed_handle.0,
            ))),
            rejected: AtomicBool::new(false),
            accepted: AtomicBool::new(false),
            queue: device.queue.clone(),
            produced,
            consumed,
            next_value: Mutex::new(1),
            slots: Mutex::new(slots),
        });
        Ok(pool)
    }

    /// Copies `rgba` into a free slot and signals its `produced` value.
    fn upload(&self, rgba: &[u8], size: PhysicalSize) -> Result<(usize, u64), RenderError> {
        let value = {
            let mut next = self.next_value.lock().unwrap_or_else(|e| e.into_inner());
            let value = *next;
            *next += 1;
            value
        };
        // SAFETY: a query on the live fence.
        let consumed = unsafe { self.consumed.GetCompletedValue() };
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let Some(index) = slots
            .iter()
            .position(|slot| slot.last_value == 0 || consumed >= slot.last_value)
        else {
            return Err(RenderError::new(
                codes::QUOTA_EXCEEDED,
                "every CPU upload slot is still on screen",
            ));
        };
        let slot = &mut slots[index];
        let width = size.width as usize;
        let height = size.height as usize;
        let row_pitch = slot.footprint.Footprint.RowPitch as usize;
        // SAFETY: the upload buffer is persistently mapped and covers
        // `row_pitch * height`; each source row is `width * 4` bytes.
        unsafe {
            for row in 0..height {
                std::ptr::copy_nonoverlapping(
                    rgba.as_ptr().add(row * width * 4),
                    (slot.mapped as *mut u8).add(row * row_pitch),
                    width * 4,
                );
            }
            slot.allocator
                .Reset()
                .map_err(|error| windows_error("cannot reset the upload allocator", error))?;
            slot.list
                .Reset(&slot.allocator, None)
                .map_err(|error| windows_error("cannot reset the upload list", error))?;
            let to_copy = transition(
                &slot.texture,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            slot.list.ResourceBarrier(&[to_copy]);
            let destination = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(slot.texture.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let source = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(slot.upload.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: slot.footprint,
                },
            };
            let region = D3D12_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: size.width,
                bottom: size.height,
                back: 1,
            };
            slot.list
                .CopyTextureRegion(&destination, 0, 0, 0, &source, Some(&region));
            let to_common = transition(
                &slot.texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            );
            slot.list.ResourceBarrier(&[to_common]);
            slot.list
                .Close()
                .map_err(|error| windows_error("cannot close the upload list", error))?;
            let list: ID3D12CommandList = slot
                .list
                .cast()
                .map_err(|error| windows_error("cannot cast the upload list", error))?;
            self.queue.ExecuteCommandLists(&[Some(list)]);
            self.queue
                .Signal(&self.produced, value)
                .map_err(|error| windows_error("cannot signal the upload fence", error))?;
        }
        slot.last_value = value;
        Ok((index, value))
    }
}

impl TexturePool for Pool {
    fn adapter_luid(&self) -> AdapterLuid {
        self.luid
    }

    fn size(&self) -> PhysicalSize {
        self.size
    }

    fn take_handles(&self) -> Option<SharedHandles> {
        self.handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    fn mark_accepted(&self) {
        self.accepted.store(true, Ordering::Release);
    }

    fn reject(&self, retry: bool) {
        if !retry {
            self.rejected.store(true, Ordering::Release);
        }
    }
}

/// Wraps a Win32 failure with the operation that failed.
fn windows_error(context: &str, error: windows::core::Error) -> RenderError {
    RenderError::unavailable(format!("{context}: {error}"))
}

/// Builds one slot's shared texture, upload buffer and command objects.
fn create_slot(
    device: &ID3D12Device,
    size: PhysicalSize,
    texture: ID3D12Resource,
) -> Result<Slot, RenderError> {
    let desc = texture_desc(size);
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut rows = 0_u32;
    let mut row_size = 0_u64;
    let mut total = 0_u64;
    // SAFETY: an out-parameter query for the texture's single subresource.
    unsafe {
        device.GetCopyableFootprints(
            &desc,
            0,
            1,
            0,
            Some(&mut footprint),
            Some(&mut rows),
            Some(&mut row_size),
            Some(&mut total),
        );
    }
    let upload_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let upload = create_resource(
        device,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_HEAP_FLAG_NONE,
        &upload_desc,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let mut mapped = std::ptr::null_mut();
    // SAFETY: a persistent map of the whole upload buffer; it stays mapped
    // for the resource's lifetime.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }
        .map_err(|error| windows_error("cannot map the upload buffer", error))?;
    // SAFETY: command objects on the live device.
    let allocator = unsafe {
        device.CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT)
    }
    .map_err(|error| windows_error("cannot create an upload allocator", error))?;
    let list = unsafe {
        device.CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &allocator,
            None,
        )
    }
    .map_err(|error| windows_error("cannot create an upload list", error))?;
    // The list comes back recording: close it, or the allocator cannot be
    // reset before the first upload (E_FAIL on `Reset`).
    // SAFETY: closing a list that has recorded nothing.
    unsafe { list.Close() }
        .map_err(|error| windows_error("cannot close the upload list", error))?;
    let _ = row_size;
    Ok(Slot {
        texture,
        upload,
        mapped: mapped as usize,
        footprint,
        allocator,
        list,
        last_value: 0,
    })
}

/// A transition barrier for a whole resource.
fn transition(
    resource: &ID3D12Resource,
    before: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
    after: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// The RGBA8 texture description a shared frame is uploaded into.
fn texture_desc(size: PhysicalSize) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size.width.max(1)),
        Height: size.height.max(1),
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        // The same flags the wgpu backend's shared pool uses: a D3D11 device
        // opens a D3D12 texture only when it allows simultaneous access, and
        // the render-target flag keeps the resource in the shareable shape
        // the interop path expects (`OpenSharedResource1` answers
        // `E_INVALIDARG` otherwise).
        Flags: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
            | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    }
}

/// Creates one shareable RGBA8 texture and exports its NT handle.
fn create_shared_texture(
    device: &ID3D12Device,
    size: PhysicalSize,
) -> Result<(ID3D12Resource, HANDLE), RenderError> {
    let texture = create_resource(
        device,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_HEAP_FLAG_SHARED,
        &texture_desc(size),
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let child: ID3D12DeviceChild = texture
        .cast()
        .map_err(|error| windows_error("cannot reach the shared texture", error))?;
    // SAFETY: a live resource of a shared heap; default access and no name.
    let handle = unsafe { device.CreateSharedHandle(&child, None, GENERIC_ALL.0, PCWSTR::null()) }
        .map_err(|error| windows_error("cannot export a shared texture", error))?;
    Ok((texture, handle))
}

/// Creates one shareable fence and exports its NT handle.
fn create_shared_fence(device: &ID3D12Device) -> Result<(ID3D12Fence, HANDLE), RenderError> {
    // SAFETY: a plain shared fence starting at zero.
    let fence = unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_SHARED) }
        .map_err(|error| windows_error("cannot create a shared fence", error))?;
    let child: ID3D12DeviceChild = fence
        .cast()
        .map_err(|error| windows_error("cannot reach the shared fence", error))?;
    // SAFETY: a live shared fence; default access and no name.
    let handle = unsafe { device.CreateSharedHandle(&child, None, GENERIC_ALL.0, PCWSTR::null()) }
        .map_err(|error| windows_error("cannot export a shared fence", error))?;
    Ok((fence, handle))
}

/// Creates a committed resource and returns it.
fn create_resource(
    device: &ID3D12Device,
    heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
    heap_flags: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_FLAGS,
    desc: &D3D12_RESOURCE_DESC,
    state: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, RenderError> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: a committed-resource creation with a fully initialised heap and
    // description.
    unsafe { device.CreateCommittedResource(&heap, heap_flags, desc, state, None, &mut resource) }
        .map_err(|error| windows_error("cannot create a D3D12 resource", error))?;
    resource.ok_or_else(|| RenderError::unavailable("D3D12 returned no resource"))
}
