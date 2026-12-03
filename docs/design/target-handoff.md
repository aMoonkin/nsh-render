# Host-owned render targets (stage 2)

Status: design, planned for **Phase 2** ([roadmap](../roadmap.md), item 16). This is the evolution after the zero-copy
contract: instead of a source producing a frame and handing it over, the host
owns the target pool and a source renders into a target the host can show.

## 1. Why

Today every source owns its presentation memory: a GPU source creates an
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

## 2. API sketch

```rust
/// The host-owned target pool a presenter exposes to a source.
pub trait Targets: Send + Sync + 'static {
    /// A target the source can render into now, or `None` while every slot
    /// is still on screen.
    fn acquire(&self) -> Option<Target>;
    /// The target's shape: extent, texel format, color space, samples.
    fn description(&self) -> TargetDescription;
}

/// One acquired target. Dropping it without `submit` returns it unused.
pub struct Target {
    // opaque to the contract; the platform handle is behind a method
}

impl Target {
    /// The platform object a source imports as its render target: an
    /// `IOSurfaceRef`, an `ID3D12Resource`, a `wgpu::Texture`, a canvas
    /// texture.
    pub fn handle(&self) -> TargetHandle<'_>;
    /// The extent the source must render.
    pub fn size(&self) -> PhysicalSize;
    /// Hands the finished frame back to the presenter and reports completion.
    fn submit(self, completion: Completion) -> Result<(), RenderError>;
}

pub struct Completion {
    /// The device generation that drew the frame (staleness gate).
    pub generation: u64,
    /// The signal the presenter waits on before showing the target.
    pub fence: Fence,
}
```

Attach would grow a target channel:

```rust
pub struct ViewBinding {
    pub outlet: FrameOutlet,
    pub events: EventSink,
    pub size: PhysicalSize,
    pub scale: f32,
    /// Stage 2: the host's own target pool, when the presenter has one.
    pub targets: Option<Arc<dyn Targets>>,
}
```

`FrameOutlet` stays for pushing sources that keep their own pool; a source
with `targets` renders into the host's slots and calls `Target::submit`.
The existing `Frame::Surface`/`Frame::Shared` variants remain as the
compatibility path until every presenter owns a pool.

## 3. Completion: who waits for the GPU

The hard part is not allocation; it is telling the presenter when a target's
pixels are safe to composite.

### Apple / Metal

A Metal command buffer can signal an `MTLSharedEvent`. Core Animation does
not wait on an `MTLSharedEvent` — `CALayer.contents` is set and the window
server composites whenever it likes. There is no "present after event"
primitive for a layer's contents.

Choice: **double-buffer and wait before submit.**

- The source renders into slot A, signals its own `MTLSharedEvent`, and
  submits.
- The presenter waits on the event (a bounded wait on the main thread) before
  setting `layer.contents = surfaceA`.
- The next acquire returns slot B, never A, until A leaves the screen.
- `IOSurfaceIsInUse` plus the "slot on screen" rule (already implemented in
  `crates/nsh-render-wgpu/src/present/mod.rs`) decide when A is reusable.

The wait is on the main thread, so the source must have finished its
submission before `submit` returns; a source whose queue is deeper than one
frame would stall the UI. This is the same constraint the current synchronous
presenter has, so it is not a regression, but it is the reason not to promise
"fully asynchronous" Apple presentation.

### Windows / D3D12

A shared `ID3D12Fence` is waitable by the host's D3D11 device
(`ID3D11DeviceContext4::Wait`, `ID3D11Fence`) and by DirectComposition's
composition surface. The existing shared-texture pool already implements
exactly this: the worker signals `produced`, the host waits before its copy
and signals `consumed` after. Stage 2 reuses it.

Choice: **the host's fence is the completion signal.** `Target::submit` takes
the produced value; the presenter waits on its own queue, copies or composites,
and signals consumed. No CPU wait on the render thread.

### Web / WebGPU

`GPUCanvasContext::getCurrentTexture()` gives the texture the browser
composites; the source renders into it and the browser presents at the next
animation frame. There is no explicit fence to hand over — the queue's
submission order is the completion. The web route is therefore the easiest if
the canvas handle exists, and the research in `docs/design/web-canvas.md`
lists that as the upstream requirement.

## 4. Precedent in the codebase

The contract already has the pieces, written for the source-owned model:

- `crates/nsh-render-wgpu/src/present/iosurface.rs:59,74` imports a retained
  IOSurface into a wgpu texture (`hal::metal::Device::texture_from_raw` then
  `create_texture_from_hal`). A host-owned IOSurface would take the same two
  calls, with the surface made by the presenter.
- `crates/nsh-render-wgpu/src/present/shared_texture.rs:598,612` adopts a raw
  D3D12 resource as a wgpu texture and exports/opens NT handles. A
  host-owned shared texture reverses the direction: the presenter creates the
  resource and the source adopts it.
- `crates/nsh-render-core/src/presenter.rs` already defines `TexturePool`,
  `SharedHandles`, `TARGET_SLOTS` and the `mark_accepted`/`reject` handshake;
  stage 2 can reuse the trait's shape for the host side.

The neutral renderer (`nsh-render-scene-wgpu`) takes raw wgpu handles, so a
host-owned `wgpu::Texture` can be rendered into without changing the scene
layer; only the `nsh-render-wgpu` pool and the platform presenters change.

## 5. Migration

1. **Contract** (minor): add `Targets`, `Target`, `TargetDescription`,
   `TargetHandle`, `Completion`; add `ViewBinding::targets`. Keep
   `Frame::Surface`/`Shared` and `FrameOutlet` untouched — this is additive.
2. **Host presenters** (macOS first): build a `Targets` over the existing
   slot logic, expose it at attach, and accept `Target::submit` as an
   alternative to a delivered `Frame`. Reuse `IOSurfaceIsInUse`.
3. **Built-in backend**: `nsh-render-wgpu`'s worker acquires from
   `binding.targets` when present and otherwise keeps its own pool. The
   Apple and Windows pools become the fallback for a host that offers no
   targets.
4. **CPU helper**: `cpu::surface`/`cpu::shared` become the fallback; with a
   host target, a CPU source writes straight into the host's mapped buffer
   (the one remaining copy becomes a memcpy the source does, not a second
   allocation).
5. **Web**: after the upstream canvas handle lands, wire the same `Target`
   over `getCurrentTexture`.
6. **Remove** the source-owned pool path once every presenter offers targets
   and third-party examples have migrated. That is a breaking change and gets
   its own release note.

## 6. Risks

- **wgpu-hal version drift.** `texture_from_raw`/`create_texture_from_hal`
  are `unsafe` hal APIs pinned to the wgpu version (`wgpu-hal 29.0.4`). A
  host-owned texture must be created with the same wgpu version the source
  imports with, or the hal types disagree. The workspace pins one wgpu, and
  the facade re-exports it, but a future wgpu bump is a coordinated change
  across `nsh-render-wgpu`, the platform crates and any `WgpuScene`.
- **Ownership across the boundary.** A `Target` must not outlive its pool, and
  the presenter must not composite it after `submit` returned it to the pool.
  The current `TARGET_SLOTS` + release-ledger rules bound this; stage 2 must
  keep an equivalent rule on the host side, or a source can render into a
  texture the compositor is reading.
- **Apple's synchronous wait.** Waiting on the main thread before
  `layer.contents` is a hard latency floor. A source that wants deeper
  pipelining cannot get it on macOS without a different compositor primitive
  (a private `CAMetalLayer` swapchain rather than layer contents), which is a
  larger change than this contract.
- **Device identity.** A host-owned target is only valid on the host's device
  and adapter. The LUID check that guards the shared-texture path must guard
  the target pool too, and a device restart invalidates every outstanding
  target.
- **Capability negotiation.** `TargetDescription` lets the host grant what it
  can show (format, samples, color space); this is the natural home for the
  "render target capability protocol" roadmap item, so stage 2 should land
  with it rather than inventing a second negotiation path.
