# Host-owned render targets (stage 2)

Status: **implemented** for Linux (host-owned CPU `CpuPixels` and DMA-BUF
slots), macOS, iOS, Windows, the CPU backend and the web (Phase 2,
[roadmap](../roadmap.md) items 16 and 17). The host owns the target pool and a
source renders into a target the host can show:

- **macOS / iOS** — the shared `nsh-render-apple` `AppleTargetPool` hands out
  `IOSurface` slots from a generation pool; a CPU source maps one with
  `IOSurfaceLock` and writes the granted BGRA8 rows directly. Submission is
  non-blocking: the worker registers a `queue.on_submitted_work_done`
  callback, and the presenter composites from the coalescing mailbox without
  ever waiting on the main thread. On iOS the same pool backs UIKit's view
  layer: `CALayer.contents` takes the surface inside a `CATransaction` with
  actions disabled, a `CADisplayLink` drives a driven source's clock
  (ProMotion range with an 80 Hz floor), and scene/application lifecycle
  notifications pause the link and report the viewport hidden at once on
  resign-active or background so no Metal work is submitted while backgrounded.
- **Windows** — `WindowsTargetPool` backs a generation with either D3D11
  shared textures and two shared fences (a GPU source: the D3D12 worker opens
  the NT handles, renders into the shared texture and signals `produced`, and
  the D3D11 host waits on the GPU — never the CPU — before its copy and signals
  `consumed`), or pre-allocated RGBA8 `CpuPixels` slots (a CPU source: it
  writes the granted rows directly and the host uploads the slot with one
  synchronous `UpdateSubresource`). The source's preferred presentation mode
  picks the backing.
- **Linux** — `LinuxTargetPool` backs a CPU source with RGBA8 `CpuPixels`
  slots and a DMA-BUF-capable GPU source with `TargetHandle::DmaBuf` slots.
  DMA-BUF slots are allocated through dynamically loaded `libgbm.so.1` on a
  DRM render node (using `gbm_bo_create_with_modifiers2` for display-advertised
  modifiers, with a linear fallback) or through `/dev/udmabuf` as a headless
  linear fallback when no render node is available; a source acquires a slot,
  imports the granted plane descriptors, and submits with `TargetSync::Ready`
  or a Linux `TargetSync::SyncFd`. The pool duplicates and validates the slot's
  plane descriptors into a `DmaBufFrame` and forwards any sync fd through the
  host's `FrameOutlet`. The slot stays leased until the delivery carrying the
  frame is released by the presenter.
- **`nsh-render-wgpu`** — `HostTargets` adapts any `Targets` pool for one
  device generation: a per-slot import cache (`(size, format, sample_count)`
  keyed, rebuilt on a `pool_generation` bump), an MSAA render attachment that
  resolves into the single-sampled host target, and a non-blocking completion
  channel. On Linux it imports host DMA-BUF planes into a `wgpu::Texture`
  through Vulkan external memory (`VK_EXT_external_memory_dma_buf` /
  `VK_KHR_external_memory_fd`), honoring DRM modifiers when
  `VK_EXT_image_drm_format_modifier` is enabled, with acquire/release barriers
  and optional sync-fd completion.
- **`nsh-render-cpu`** — a CPU source writes `TargetHandle::CpuPixels`
  directly through `write_pixels_into_target`, rejecting an under-sized
  mapping or a source frame whose length is not exactly the granted extent.
- **Web** — `WebTargetPool` backs one host-owned `<canvas>` registered by the
  page's `nsh-render.surface` component. A GPU source receives
  `TargetHandle::WebCanvas { surface_id }`, resolves it with
  `nsh_render_web::canvas_for_surface` and presents through a `wgpu::Surface`
  on the shared `GPUDevice` (4× MSAA resolve, `readbackBytes` 0,
  `PresentMode::WebGpuCanvas`); a CPU source writes a reusable RGBA8 buffer
  that the pool puts on a 2D canvas with one `putImageData`
  (`PresentMode::Upload`). Without a canvas the presenter keeps the stage 1
  `<Image>` + PNG `Blob` URL path.
- **BYOR examples** — `minimal-source` and `vello-source` render into
  `ViewBinding::targets` when the host attaches one (including the shared
  `AppleTargetPool` on iOS), and keep the stage 1 `FrameOutlet` path
  otherwise. `vulkan-source` does the same on the desktop hosts — macOS,
  Windows and Linux — and keeps the stage 1 path otherwise. It imports the host's
  `IOSurface` through `VK_EXT_metal_objects` on macOS (submitting
  `TargetSync::Ready`), the shared D3D12 texture plus a timeline semaphore
  imported from the host's produced fence on Windows (submitting
  `TargetCompletion::fence`), and on Linux the `TargetHandle::DmaBuf` plane
  descriptors into its own Vulkan image memory with explicit DRM-modifier
  plane layouts, release/acquire barriers and sync-fd export when the device
  supports external signal semaphores (falling back to `TargetSync::Ready`),
  from a generation-keyed import cache.

The Linux GTK presenter (`crates/nsh-render-linux`) provides the portable
`Frame::Readback` path, GTK `GdkDmabufTexture` import for `Frame::DmaBuf`
with explicit sync-fd attachment (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`, polling
fallback) and RGBA8/BGRA8 format fallback negotiation. The wgpu backend's
Vulkan DMA-BUF producer supports display-advertised modifiers with a linear
fallback and falls back to CPU readback when export is unavailable; the
host-owned `LinuxTargetPool` serves both `CpuPixels` slots and
`TargetHandle::DmaBuf` slots via `libgbm.so.1` or `/dev/udmabuf`. Headless
Xvfb + lavapipe CI exercises the Linux CPU/DMA-BUF pools, `HostTargets` import
and `vulkan-source` Linux import; real GPU Wayland/X11 compositor validation
remains the final hardware-only check. Still remaining for later phases:
Windows per-view visibility / per-window DPI (upstream, spec in
[upstream-nsh-windows.md](upstream-nsh-windows.md)), the Android presenter
(Phase 4; the iOS presenter has landed), and removal of the stage 1
source-owned compatibility path once migration completes (Phase 4).

## 1. Why

In stage 1 every source owns its presentation memory: a GPU source creates an
IOSurface or a shared texture, and the framework copies a CPU source's pixels
into one (`nsh_render::cpu::surface` / `cpu::shared`). That keeps the
contract simple, but it has three costs:

- A CPU source pays one framework upload it does not need; a host-owned
  target could be a mapped buffer the source writes directly.
- Every source duplicates the pool lifecycle, the fence handshake and the
  in-use rules the presenters already know.
- A source cannot ask for a target shape the host knows is presentable (the
  granted format, sample count, or a canvas texture on the web); it guesses
  with `SourceCapabilities`.

Stage 2 inverts the flow: the host's presenter owns the slots; a source
acquires a target, draws into it, and submits it back.

## 2. The shipped API

The contract lives in `crates/nsh-render-core/src/targets.rs`; a presenter
implements `Targets`, and a source consumes the `AcquiredTarget` it hands out.

```rust
/// The host-owned target pool a presenter exposes to a source.
pub trait Targets: Send + Sync + 'static {
    /// The extent, texel format, color space, alpha, sample count and depth
    /// the host currently grants.
    fn description(&self) -> TargetDescription;
    /// A target the source can render into now, or `None` while every slot
    /// is still held by the presentation side.
    fn acquire(&self) -> Option<AcquiredTarget>;
    /// Windows: the adapter both devices must share. `None` elsewhere.
    #[cfg(target_os = "windows")]
    fn adapter_luid(&self) -> Option<AdapterLuid> { None }
}

pub struct TargetDescription {
    pub pool_generation: u64,   // bumps on resize / device restart
    pub size: PhysicalSize,
    pub format: FrameFormat,
    pub color_space: ColorSpace,
    pub alpha: AlphaMode,
    pub sample_count: u32,      // host targets are always single-sampled
    pub slot_count: usize,
}

/// The shape a source would like, when the presenter builds its pool from
/// `Renderer::target_hint`.
pub struct TargetHint {
    pub format: FrameFormat,
    pub color_space: ColorSpace,
    pub alpha: AlphaMode,
    pub slot_count: usize,
}

/// One acquired target; dropping it without `submit` returns it unused.
pub struct AcquiredTarget { /* pool_generation, slot_index, size, lease */ }

impl AcquiredTarget {
    pub fn pool_generation(&self) -> u64;
    pub fn slot_index(&self) -> usize;
    /// The extent the source must render.
    pub fn size(&self) -> PhysicalSize;
    /// The platform object to import as the render target.
    pub fn handle(&mut self) -> TargetHandle<'_>;
    /// Hands the finished frame back to the presenter.
    pub fn submit(self, completion: TargetCompletion) -> Result<(), RenderError>;
}

/// The platform object a source imports.
pub enum TargetHandle<'a> {
    #[cfg(target_vendor = "apple")]
    IoSurface(NonNull<c_void>),
    #[cfg(target_os = "windows")]
    SharedD3d12 {
        texture_handle: *mut c_void,
        produced_fence: *mut c_void,
        consumed_fence: *mut c_void,
        next_fence_value: u64,
    },
    #[cfg(target_os = "linux")]
    DmaBuf {
        planes: [Option<TargetDmaBufPlane<'a>>; 4],
        plane_count: usize,
        modifier: u64,
    },
    #[cfg(target_arch = "wasm32")]
    WebCanvas { surface_id: u64 },
    CpuPixels { bytes: &'a mut [u8], padded_bytes_per_row: u32 },
}

/// What a source reports on submit.
pub struct TargetCompletion {
    /// The source's device generation (a presenter drops stale ones).
    pub source_generation: u64,
    /// Ready, a Windows fence value, or a Linux sync fd.
    pub sync: TargetSync,
}

/// The host's pool-side lease lifecycle; a source never implements this.
pub trait TargetLease: Send + 'static {
    fn handle(&mut self) -> TargetHandle<'_>;
    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError>;
    fn release(self: Box<Self>);
}
```

Attach carries the pool:

```rust
pub struct ViewBinding {
    pub outlet: FrameOutlet,
    pub events: EventSink,
    pub size: PhysicalSize,
    pub scale: f32,
    /// Stage 2: the host's own target pool, when the presenter has one.
    pub targets: Option<Arc<dyn Targets>>,
}

pub trait Renderer {
    /// The target shape the host may build its pool from.
    fn target_hint(&self) -> TargetHint { /* default */ }
    // ...
}
```

`FrameOutlet` stays for pushing sources that keep their own pool; a source
with `targets` renders into the host's slots and calls
`AcquiredTarget::submit`. The existing `Frame::Surface`/`Frame::Shared`/
`Frame::DmaBuf` variants remain as the compatibility path until every
presenter owns a pool. The platform hosts build an `AppleTargetPool` /
`WindowsTargetPool` / `LinuxTargetPool` from the source's `target_hint`
(falling back to the platform default) and attach it; a host with no pool
leaves `targets` `None` and the source keeps the stage 1 path.

## 3. Completion: who waits for the GPU

The hard part is not allocation; it is telling the presenter when a target's
pixels are safe to composite.

### Apple / Metal

A Metal command buffer can signal an `MTLSharedEvent`, but Core Animation does
not wait on one — `CALayer.contents` is set and the window server composites
whenever it likes. There is no "present after event" primitive for a layer's
contents.

The implementation is **non-blocking on the main thread**:

- The worker renders into the acquired IOSurface, submits the queue, and
  registers `wgpu::Queue::on_submitted_work_done`. The callback runs off the
  main thread on the worker's completion path.
- When it fires, the worker submits `TargetCompletion::ready(source_generation)`
  to the pool. `AppleTargetPool` routes the surface through the host's
  `FrameOutlet` and `CoalescingMailbox` exactly like a stage 1 frame, so the
  main-thread presenter, statistics and capture need no second code path.
- The main thread **never blocks**: it drains the newest delivery from the
  mailbox, retains the IOSurface and sets `layer.contents`. A superseded
  delivery drops at once and releases its slot.
- A submitted target stays borrowed while it waits in the mailbox; a slot is
  reusable only when no lease holds it, the layer did not take it, and
  `IOSurfaceIsInUse` is false. The slot the layer last confirmed on screen
  stays out of the pool until a newer frame's presenter confirms it took that
  frame.

The source's queue depth is therefore not tied to the UI thread: a deeper
queue simply means the completion callback arrives later, and the pool refuses
to acquire until the slot returns.

### Windows / D3D12

A shared `ID3D12Fence` is waitable by the host's D3D11 device
(`ID3D11DeviceContext4::Wait`, `ID3D11Fence`) and by DirectComposition's
composition surface. `WindowsTargetPool` implements exactly this: the D3D12
worker opens the shared texture and fence NT handles, renders, and signals
`produced` at `next_fence_value`; it reports that value through
`TargetCompletion::fence`. The D3D11 host waits for the value on its GPU,
copies or composites, and signals `consumed`. The worker may render into the
slot again only once `consumed` reached the value the host recorded. No CPU
wait happens on either side.

### Windows / CPU direct write

A CPU source's preferred presentation mode is `Readback`, so the Windows pool
backs its generation with `CpuGenerationPool` instead of shared textures: a
generation of pre-allocated RGBA8 slots, the D3D11 snapshot's layout, exposed
through `TargetHandle::CpuPixels` at the granted row pitch. The source writes
the rows and submits `TargetSync::Ready`; the D3D11 host uploads the slot into
its snapshot with one synchronous `UpdateSubresource` and releases the slot
before returning. No fence is involved, and the upload is the hand-off — not a
`CopyResource` from another texture — so draw, capture and skip accounting are
identical to the shared path. This is what makes `nsh-render-windows` a
Stage 2 host for CPU sources on Windows; `minimal-source` and `vello-source`
use it, and `examples/vulkan-source` exercises the shared-texture backing.

### Linux / DMA-BUF

`LinuxTargetPool` accepts `TargetSync::Ready` or `TargetSync::SyncFd` for a
DMA-BUF slot (the CPU `CpuPixels` backing accepts only `Ready`). On submit it
duplicates the slot's plane descriptors and validates them into a
`DmaBufFrame` (forwarding the sync fd when one was supplied) and routes the
frame through the worker's `FrameOutlet`; the slot remains leased via the
generation pool until the delivery is dropped by the presenter. A GPU
producer (`nsh-render-wgpu`, or `vulkan-source` on Linux) exports its Vulkan
signal semaphore as a `SYNC_FD` through `VK_KHR_external_semaphore_fd` and
reports `TargetSync::SyncFd`, falling back to waiting for its local fence and
reporting `TargetSync::Ready` when external semaphore export is unavailable.
The GTK presenter imports the sync fd on each DMA-BUF plane with
`DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (or polls the fd with a bounded timeout when
the ioctl is unavailable), keeping the slot's descriptors and hold alive in
the `GdkDmabufTexture` release callback until GTK finalizes the texture. The
worker's `HostTargets` adapter performs Vulkan external acquire/release
barriers around the imported image when a slot is reused.

### Web / WebGPU

`GPUCanvasContext::getCurrentTexture()` gives the texture the browser
composites; the source renders into it and the browser presents at the next
animation frame. There is no explicit fence to hand over — the queue's
submission order is the completion.

The web pool implements this in `crates/nsh-render-web/src/targets/wasm.rs`:
the page's `nsh-render.surface` component (`ts/web-host.js`) creates the
`<canvas>` and reports its id, the presenter attaches a `WebTargetPool`, and a
GPU source receives `TargetHandle::WebCanvas { surface_id }`. The source
resolves the element with the public `nsh_render_web::canvas_for_surface`,
configures a `wgpu::Surface` on the domain's shared device, renders with 4×
MSAA resolved into the swap-chain texture and presents in place. Captures copy
the swap-chain texture only when a command asks; normal frames encode no PNG.
A CPU source instead writes `TargetHandle::CpuPixels` and the pool presents it
with one `putImageData` (`PresentMode::Upload`). Without a `web.host` module the
presenter falls back to the stage 1 `<Image>` + PNG `Blob` URL path. The full
architecture is in [web-canvas.md](web-canvas.md).

## 4. Precedent in the codebase

Stage 1 already had the pieces, written for the source-owned model; stage 2
reverses their direction:

- `crates/nsh-render-wgpu/src/present/host.rs` imports a host-owned IOSurface
  into a wgpu texture (`hal::metal::Device::texture_from_raw` then
  `create_texture_from_hal`) and caches the import per slot. The same two
  calls served stage 1's source-owned IOSurface
  (`crates/nsh-render-wgpu/src/present/iosurface.rs`).
- `crates/nsh-render-wgpu/src/present/host.rs` opens a host-owned D3D12
  shared resource and its fences with `OpenSharedHandle`; stage 1's
  `present/shared_texture.rs` exports the same objects in the other
  direction.
- `crates/nsh-render-apple/src/targets.rs` (`AppleTargetPool`) and
  `crates/nsh-render-windows/src/targets.rs` (`WindowsTargetPool`) own the
  host side. They reuse the stage 1 slot rules — `IOSurfaceIsInUse`, the
  on-screen slot, the consumed fence — and route a submitted target through
  the existing `FrameOutlet`, so the presenters need no second path.

The neutral renderer (`nsh-render-scene-wgpu`) takes raw wgpu handles, so a
host-owned `wgpu::Texture` is rendered into without changing the scene layer;
only the `nsh-render-wgpu` adapter and the platform presenters changed.

## 5. Migration status

1. **Contract — landed.** `Targets`, `TargetDescription`, `TargetHint`,
   `AcquiredTarget`, `TargetHandle`, `TargetCompletion`, `TargetSync`,
   `TargetLease`, `ViewBinding::targets` and `Renderer::target_hint` live in
   `nsh-render-core`. `Frame::Surface`/`Shared` and `FrameOutlet` are
   untouched; the change is additive.
2. **Host presenters — landed.** macOS and iOS (the shared
   `AppleTargetPool`), Windows (`WindowsTargetPool`) and Linux
   (`LinuxTargetPool`) build a pool from the source's hint (platform default
   otherwise), attach it, and accept
   `AcquiredTarget::submit` as an alternative to a delivered `Frame`. They
   reuse the stage 1 slot rules. On Windows the source's preferred mode picks
   the shared-texture backing (GPU) or the `CpuPixels` backing (CPU); on Linux
   `LinuxTargetPool` grants `CpuPixels` or `TargetHandle::DmaBuf` slots via
   `libgbm.so.1` or `/dev/udmabuf`. Both Windows backings and the
   shared-texture import path have run on real Windows hardware — an RTX 5070
   alongside an AMD Radeon iGPU — including a live `dcc-demo` capture; the
   Linux pools and their import paths are exercised under headless Xvfb +
   lavapipe CI.
3. **Built-in backend — landed.** `nsh-render-wgpu`'s worker wraps
   `binding.targets` in `HostTargets` when present and otherwise keeps its own
   pool. `HostTargets` caches one import per slot, rebuilds it when the host's
   `pool_generation` moves, resolves MSAA into the single-sampled host
   target, and imports Linux DMA-BUF planes through Vulkan external memory
   (with DRM modifier support and external acquire/release barriers).
4. **CPU helper — landed.** `cpu::surface`/`cpu::shared` remain the stage 1
   fallback; with a host target a CPU source writes `TargetHandle::CpuPixels`
   directly. `nsh-render-cpu` rejects an under-sized mapping and a source
   frame whose length is not exactly the granted extent, so a shrink resize
   cannot copy sheared rows from a stale, larger buffer.
5. **BYOR examples — landed.** `examples/minimal-source` and
   `examples/vello-source` consume `ViewBinding::targets` on every host
   with a pool, including iOS; the latter also
   checks the acquired extent against the frame it rendered before copying.
   `examples/vulkan-source` imports the host target into Vulkan: an
   `IOSurface` through `VK_EXT_metal_objects` on macOS (`TargetSync::Ready`),
   a shared D3D12 texture plus a timeline semaphore imported from the host's
   produced fence on Windows (`TargetCompletion::fence`), and on Linux the
   `TargetHandle::DmaBuf` planes into a Vulkan image imported with
   `VK_KHR_external_memory_fd` (`DMA_BUF_EXT`), explicit DRM-modifier layouts
   and release/acquire barriers, submitting `TargetSync::SyncFd` when external
   signal semaphores are supported (else `TargetSync::Ready`). All three keep
   the stage 1 path when no pool is attached.
6. **Web — landed.** `WebTargetPool` attaches to the page's
   `nsh-render.surface` canvas. A GPU source resolves
   `TargetHandle::WebCanvas { surface_id }` with the public
   `nsh_render_web::canvas_for_surface` and presents through a `wgpu::Surface`
   on the domain's shared `GPUDevice` — 4× MSAA resolve, `readbackBytes` 0,
   `PresentMode::WebGpuCanvas`, and captures only on demand. A CPU source
   writes the pool's reusable RGBA8 buffer and the host presents it with one
   `putImageData` (`PresentMode::Upload`). Without a `web.host` module the
   presenter keeps the stage 1 `<Image>` + PNG `Blob` URL path.
7. **Remove** the source-owned pool path once every presenter offers targets
   and third-party examples have migrated. That is a breaking change and gets
   its own release note (Phase 4).

## 6. Risks

- **wgpu-hal version drift.** `texture_from_raw`/`create_texture_from_hal`
  are `unsafe` hal APIs pinned to the wgpu version (`wgpu-hal 29.0.4`). A
  host-owned texture must be created with the same wgpu version the source
  imports with, or the hal types disagree. The workspace pins one wgpu, and
  the facade re-exports it, but a future wgpu bump is a coordinated change
  across `nsh-render-wgpu`, the platform crates and any `WgpuScene`.
- **Ownership across the boundary.** An `AcquiredTarget` must not outlive its
  pool, and a presenter must not composite a target after its lease was
  submitted. The host pools keep a per-generation ledger: a submitted target
  stays borrowed until the presentation side returns it, and an unsubmitted
  one releases when `AcquiredTarget` drops. A device restart drops in-flight
  leases unsubmitted, so each slot returns to the host's pool rather than
  leaking.
- **Completion ordering.** A lost completion callback would leave a slot
  borrowed until its generation is dropped. `HostTargets` registers
  `queue.on_submitted_work_done` per frame and also drops every in-flight
  lease when the generation dies, so a device loss cannot strand a slot.
- **Device identity.** A host-owned target is only valid on the host's device
  and adapter. The Windows pool reports its LUID through
  `Targets::adapter_luid` and the worker pins to it; a device restart
  invalidates every outstanding target.
- **Capability negotiation.** `TargetDescription` lets the host grant what it
  can show (format, samples, color space); it is the natural home for the
  "render target capability protocol" roadmap item, so stage 2 landed with it
  rather than inventing a second negotiation path.
