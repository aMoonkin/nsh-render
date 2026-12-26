# Architecture

This document records the crate and module boundaries, the ownership rules
around the GPU, the wire protocol and the platform differences. It is the
reference the framework's reviews and tests assume.

nsh-render is a bridge between a renderer and a Native Shell window. An
application that already owns a renderer (Vulkan, Metal, a custom engine)
hands the library frames, and the library puts them on screen. The native
view, composition, the zero-copy transport and its fence, DPI, visibility,
back pressure, input, statistics and lifecycle are the library's side of
the contract. The renderer's side is one trait, `Renderer`.

The library also ships a renderer of its own. An application with no renderer
implements `Scene`, a small draw vocabulary (procedural meshes, line segments,
one directional light, flat or Lambert shading, picking), and the framework's
wgpu or software backend draws it. This renderer is a starter and the
reference consumer of the bridge contract. It reaches the hosts through
`RuntimeSource` like any other source, and nothing it can do is closed to an
external engine.

Two consumers, one contract. The presenters on macOS, iOS, Windows, Linux and
the web are written against the bridge contract alone and do not know the scene
vocabulary exists; replacing or removing the built-in renderer does not
touch them. A renderer with its own loop presents through the outlet's
credits; a renderer that asks to be driven is ticked by the platform's
clock.

## Crates and dependency direction

![nsh-render architecture overview](images/architecture.svg)

```text
applications
  └─> nsh-render (facade) ──┬─> nsh-render-core
                            ├─> nsh-render-runtime   (wgpu feature)
                            ├─> nsh-render-scene     (wgpu feature)
                            ├─> nsh-render-wgpu      (wgpu feature)
                            ├─> nsh-render-component
                            ├─> nsh-render-linux
                            ├─> nsh-render-macos ──> nsh-render-apple (Apple only)
                            ├─> nsh-render-ios   ──> nsh-render-apple (Apple only)
                            ├─> nsh-render-windows
                            └─> nsh-render-web

vendor/nsh  (read-only upstream)
  └─ nsh-platform-linux / nsh-platform-macos / nsh-platform-ios / nsh-platform-windows
        └─ nsh-render-linux / nsh-render-macos / nsh-render-ios / nsh-render-windows

nsh-render-runtime ──> nsh-render-core
nsh-render-scene   ──> nsh-render-core
nsh-render-scene-wgpu ──> nsh-render-core, nsh-render-scene
nsh-render-wgpu  ──> nsh-render-core, nsh-render-runtime,
                     nsh-render-scene, nsh-render-scene-wgpu
nsh-render-cpu   ──> nsh-render-core, nsh-render-runtime, nsh-render-scene
nsh-render-component / nsh-render-linux / nsh-render-macos / nsh-render-ios /
nsh-render-windows ──> nsh-render-core (and their platform crate)
nsh-render-macos / nsh-render-ios ──> nsh-render-apple (and Apple system
                                          frameworks only)
nsh-render-apple ──> nsh-render-core (and Apple system frameworks only)
nsh-render-web   ──> nsh-render-core and nsh-render-component (the
                     presenter and the component registry, always);
                     its renderer feature adds nsh-render-runtime,
                     nsh-render-scene, nsh-render-scene-wgpu, wgpu
```

- **`nsh-render`** is the user-facing facade and the only crate an
  application depends on. It re-exports the bridge contract at its root and
  the enabled pieces under modules (`core`, `scene`, `backend`, `wgpu`,
  `component`, `native`, `web`). The built-in renderer is a mode:
  `renderer` (on by default) enables the backend, today `wgpu`, which pulls
  in `nsh-render-runtime`, `nsh-render-scene`, `nsh-render-wgpu` and the
  raw `wgpu` re-export; built with no default features the facade is the
  bridge contract alone, with `register_renderer` as the only registration
  entry point. It is the only crate that pairs a backend with a platform:
  `register_scene` is the application-facing entry, takes
  backend-neutral `RenderOptions` and a neutral `scene::Scene`, builds the
  backend's device domain, wraps the scene in `NeutralScene` and hands the
  platform's `register` a `RuntimeSource` over
  `WgpuRuntime<NeutralScene<S>>`; `register_wgpu_scene` is the backend-typed
  escape hatch for a custom `WgpuScene`; `register_renderer` registers a
  bring-your-own-renderer `Renderer` below the scene layer, in the
  platform's `Components` on Linux, macOS, iOS and Windows and in the web
  table on wasm. `components!` is the registration macro: one body at the
  application crate's root, taking `&nsh_render::Components` (the
  platform's registry), expanded into the four per-platform
  `#[native_components]` entries the generated native hosts call and one
  `__nsh_render_components_web` entry the crate's `#[native_module]`
  calls with its `Registry`, so the crate names no `nsh-platform-*`
  crate. `register_scene` exists on every presenter target — on wasm it
  wraps the scene in the web runtime's `PlainWebScene` — so an application's
  body needs no `#[cfg]`; the backend-typed `register_wgpu_scene` stays
  native-only (`#[cfg(not(target_arch = "wasm32"))]`).
- **`nsh-render-core`** is the bridge contract and the wire vocabulary. It
  depends only on `serde_json`; it does not depend on wgpu, NSH or a
  platform. It owns the renderer interface (`Renderer`, `FrameClock`,
  `SourceCapabilities`, `FrameKinds`, `SourceView`, `ViewBinding`,
  `AttachedView`), the presenter interface (`Frame`, `FrameDelivery`,
  `FrameOutlet`, `FrameSink`, `SharedSurface`, `SharedFrame`, `TexturePool`,
  `AdapterLuid`, `SharedHandles`, `TARGET_SLOTS`), the ordered update
  channel every source may take (`RenderUpdate`, `UpdateSink`,
  `UpdateQueue`), the event channel (`EventSink`, `RenderEvent`), input,
  presentation, statistics, the error type and the wire protocol. Its
  sources never name the scene vocabulary (enforced, I6).
- **`nsh-render-runtime`** is the hosting contract between the facade and
  a clock-driven, worker-per-view backend: `Runtime`, `ViewHandle`,
  `RuntimeSource` (the adapter from a `Runtime` to a `Renderer`), the
  hosted-renderer family's options (`RenderOptions`, `AdapterPreference`)
  and the texel-readback service (`ReadbackRequest`, `ReadbackResult`).
  `Runtime::Content` is content-agnostic. It depends on the bridge
  contract alone.
- **`nsh-render-scene`** is the starter scene vocabulary: `Scene`, its
  draw list (`Frame`), `Mesh`, `Material`, `Shading`, `Lines`, `Light`,
  `Draw`, `DrawId`, `Pick`, `PickId`, `PickKind`, `PickChannels`,
  `PickQuery`, `PickResult` and `SelectionCoordinator`. It depends on the bridge
  contract alone; a replacement vocabulary is a new crate at this
  position.
- **`nsh-render-wgpu`** owns the wgpu device domain, the scene worker, the
  GPU-side target pool and texel readback. It implements the contract's
  interfaces: `WgpuRuntime<S>` is a `Runtime`, `WgpuHandle` is a `ViewHandle`
  and (on Windows) `SharedTexturePool` is a `TexturePool`; workers emit
  `nsh_render_core::Frame` directly, and
  `WgpuDeviceDomain::frame_capabilities` declares the platform's
  `SourceCapabilities` from the granted target capabilities.
  `NeutralScene<S>` implements
  `WgpuScene` for any backend-neutral `scene::Scene`; it drives
  `nsh-render-scene-wgpu::SceneRenderer` and drains the scene's
  `Scene::take_events` queue through the worker's sink. The test-only parity check
  renders the same scene on wgpu and `nsh-render-cpu` and compares the
  pixels.
- **`nsh-render-scene-wgpu`** is the neutral draw vocabulary on wgpu:
  one pipeline per shading mode, a line pipeline, a colour-pass depth
  buffer, one flat per-draw storage buffer, a reused streaming line vertex
  buffer, an on-demand `R32Uint` id target and the per-device-generation
  mesh cache keyed by `Mesh::id`. Consecutive draws of one mesh and shading
  become one instanced draw call. The colour pipelines render at the
  granted sample count and resolve into the caller's single-sample target;
  a multisampled frame gives the id pass its own single-sample depth, so
  MSAA and picking coexist. It takes raw wgpu handles and depends
  only on the contract and wgpu, so it builds on wasm32 and Windows and is
  shared by the native worker and the web runtime; it never depends on
  `nsh-render-wgpu` or a platform crate.
- **`nsh-render-cpu`** is the deterministic software backend. It
  implements the same host interface with one worker thread per view, consumes
  the backend-neutral `scene::Frame` draw list, rasterises it into
  premultiplied RGBA8 with a depth buffer, answers picks from a second
  rasterisation into a `u32` id buffer, and delivers
  `nsh_render_core::Frame::Readback` (the contract's test/benchmark
  representation, enabled by this crate's `readback-frames` feature). It
  depends only on the contract and never on `nsh-render-wgpu`; it grants a
  sample count of 1 only and documents that there is no neutral capability
  negotiation yet.
- **`nsh-render-component`** owns the native-component host rules shared by
  the platform presenters and the web host: host props, capture environment
  variables, event forwarding, the frame gate, the JS pointer state machine
  and the pre-spawn queue. It takes `Frame` and `EventSink` from the
  contract, has no vendor, backend or platform dependency, so its logic is
  testable on any machine, and it compiles on WebAssembly — only the
  capture environment variables are native-only.
- **`nsh-render-linux` / `nsh-render-macos` / `nsh-render-ios` /
  `nsh-render-windows`** own the NSH component, the native view/window, the
  display side of the presenter, the platform clock and input mapping. All
  are generic over `S: Renderer` and register any renderer; they depend on
  the contract and (through their platform crate) the host toolkit, never on
  a backend or scene vocabulary. The Linux presenter is the portable GTK 4
  path: a leaf `RenderWidget` snapshots a `GdkMemoryTexture`, a coalescing
  mailbox hops worker frames to the GTK main context, a frame-clock tick
  callback drives driven sources, and GTK event controllers plus
  `IMMulticontext` map pointer, scroll, key, focus, text/IME, pen
  pressure/tilt and multi-touch input. The macOS and iOS presenters share
  **`nsh-render-apple`** for everything independent of AppKit/UIKit: IOSurface
  allocation and layout, the host-owned `AppleTargetPool`, the coalescing
  mailbox, the CPU upload (`cpu::surface`) and IOSurface PNG capture. The iOS
  presenter adds a UIKit `UIView` (touch/Pencil pressure and tilt, pinch,
  hover and indirect-scroll gestures, hardware key presses), a `CADisplayLink`
  clock that pauses and reports the viewport hidden immediately on
  resign-active/background notifications, and a layer-tree capture through a
  Core Graphics bitmap context.
- **`nsh-render-web`** is the web host, gated to `target_arch = "wasm32"`.
  Its presenter is the host side of the renderer interface written
  against the contract alone: it attaches one `Renderer` per view, arms a
  `requestAnimationFrame` clock only while the view is visible and
  non-empty, forwards visibility (the page's and the element's), resize,
  `devicePixelRatio` as the scale factor, the frame-rate cap and shutdown to
  the `SourceView`, reports statistics and events through the same
  `EventSink` the native hosts use, and presents each `Frame::Readback` as
  PNG bytes shown through a Blob URL. When `nsh.json` names a `web.host`, the
  page registers an `nsh-render.surface` component (`ts/web-host.js` or the
  app's copy) that creates a host-owned `<canvas>`; the presenter then attaches
  a `WebTargetPool` on `ViewBinding::targets` and a source draws into it
  instead — a GPU source resolves `TargetHandle::WebCanvas { surface_id }` with
  `nsh_render_web::canvas_for_surface` and presents through a `wgpu::Surface`
  on the domain's shared `GPUDevice` (`PresentMode::WebGpuCanvas`, 4× MSAA
  resolve, `readbackBytes` 0), while a CPU source writes a reusable RGBA8
  buffer that the pool puts on a 2D canvas with one `putImageData`
  (`PresentMode::Upload`). `Components` is the web counterpart of the native
  platform registries: the app's `components!` body fills it, `finish` installs
  the `RenderHost` class in the crate's `#[native_module]` UI set and publishes
  the sources to it, and TSX's `renderComponent` mounts one `RenderHost`
  per view. The class reuses `nsh-render-component`'s `HostProp`,
  `PointerAdapter`, `PreSpawnQueue` and `forward_event`, so the host rules
  keep one owner. The default `renderer` feature is the built-in renderer on
  web: a `WebSceneRuntime` (`Runtime`) that renders the neutral
  `scene::Scene` with the same `SceneRenderer` as the native backend, either
  presents into the host canvas or reads an offscreen target back as RGBA8 and
  presents through the outlet — attached through `RuntimeSource` exactly as on
  macOS and Windows. Built with no default features the crate is the presenter
  alone: the web host compiles with no built-in renderer in the picture, and
  `canvas_for_surface` stays exported for bring-your-own-renderer sources.

The dependency direction is checked by `scripts/verify.sh`:
`nsh-render-core` depends only on `serde_json`; `nsh-render-runtime` and
`nsh-render-scene` each depend on `nsh-render-core` alone and never on each
other; the backends, component and platform crates depend on
`nsh-render-core` and never on the facade; `nsh-render-cpu` must not depend
on `nsh-render-wgpu`; `nsh-render-scene-wgpu` may depend only on
`nsh-render-core`, `nsh-render-scene` and `wgpu`, never on
`nsh-render-wgpu` or a platform crate; `nsh-render-web`'s presenter build
(`--no-default-features`) may depend only on `nsh-render-core`, `nsh-render-component` and its wasm support crates
(`nsh-core`, `png`, `wasm-bindgen`, `web-sys`), never on a renderer crate —
the web host compiles without the built-in renderer, the same seam the
native platforms compile through; the component and platform crates must
not depend on `nsh-render-runtime`, `nsh-render-scene` or any backend; and
`nsh-render-component` must not depend on NSH, a platform crate or an
Objective-C/Win32 binding. A grep over comment-stripped sources proves the
bridge contract never names the scene vocabulary, and a
`cargo tree -p nsh-render --no-default-features` check proves the renderer
is removable. Only `nsh-render` depends on all of them: it is the single
place that knows a backend × platform pair.

## Module map

```text
crates/nsh-render/src/
  lib.rs              re-exports and the application prelude

crates/nsh-render-core/src/
  lib.rs              re-exports only
  update.rs           RenderUpdate, UpdateSink, UpdateQueue (coalescing)
  input.rs            RenderInput (pointer, scroll, pinch, key, text,
                      focus, capture), PointerInput, TextPhase, Key,
                      Modifiers, ButtonMask
  frame.rs            PhysicalSize, RenderFrame, FrameGate
  presenter.rs        Frame, FrameDelivery, FrameLease, FrameOutlet,
                      FrameSink, SharedSurface, SharedFrame, DmaBufFrame,
                      DmaBufPlane, TexturePool, AdapterLuid, SharedHandles,
                      TARGET_SLOTS
  event.rs            EventSink, RenderEvent
  source.rs           Renderer, FrameClock, SourceCapabilities,
                      FrameKinds, SourceView, ViewBinding, AttachedView
  targets.rs          Targets, TargetDescription, TargetHint,
                      AcquiredTarget, TargetHandle, TargetCompletion,
                      TargetSync, TargetLease
  presentation.rs     PresentMode, ColorSpace, AlphaMode, FrameFormat
                      (wire values unchanged)
  stats.rs            RenderStats
  error.rs            RenderError
  protocol.rs         events/props/commands/codes, stats_json, error_json,
                      typescript_declarations (Rust<->TS parity tested)

crates/nsh-render-runtime/src/
  lib.rs              re-exports only
  runtime.rs          Runtime, ViewHandle
  source.rs           RuntimeSource over a Runtime and a content factory
  options.rs          RenderOptions, AdapterPreference
  readback.rs         ReadbackRequest/Result, MAX_READBACK_BYTES

crates/nsh-render-scene/src/
  lib.rs              Scene, View, Frame (single & instanced draw list),
                      Mesh (id-keyed, optional UVs), Material, Shading,
                      Lines, Light, Draw, DrawId, Pick, PickId, PickKind,
                      PickChannels, PickQuery, PickResult,
                      SelectionCoordinator

crates/nsh-render-cpu/src/
  lib.rs              crate documentation and exports
  runtime.rs          CpuRuntime/CpuHandle: Runtime and ViewHandle, worker,
                      pick answers
  runtime/targets.rs  direct writes into TargetHandle::CpuPixels (exact-extent
                      guard, BGRA swap)
  raster.rs           the software rasteriser (meshes, shading, lines, ids,
                      on-demand depth/normal/UV buffers)

crates/nsh-render-scene-wgpu/src/
  lib.rs              SceneRenderer: pipelines (1x & MSAA), depth, per-draw
                      storage records, instanced batching, on-demand id and
                      depth/normal/UV targets, id-keyed mesh cache; raw wgpu
                      handles only
  neutral.wgsl        one vertex path per primitive, shading and id entries

crates/nsh-render-wgpu/src/
  lib.rs              public backend contract (handle, scene traits) and spawn
  runtime.rs          WgpuRuntime: Runtime and ViewHandle implementations
  control.rs          ViewportControl: the one visible/continuous/rate/size/scale state
  clock.rs            DomainClock: vsync de-duplication, fan-out, rate aggregate
  device/             domain, adapter, context, options, cache, loss
  capabilities.rs     target capability preference/grant/negotiation
  neutral.rs          NeutralScene: any scene::Scene as a WgpuScene
  present/            TargetPool, TargetSlot, TargetBacking, PresenterFacts,
                      PoolPlan/PoolDecision, host.rs (HostTargets: per-slot
                      import cache, MSAA resolve, completion),
                      readback/iosurface/dmabuf/shared_texture
  gpu_profiler.rs     GpuProfiler: one timestamp query ring per target slot,
                      named pass scopes, opportunistic map collection
  texel_readback.rs   one generation's staging buffers and pending readbacks
  event.rs            typed host-event payloads and their one wire()
  worker/             mod (loop), message, schedule, recovery, pacing,
                      generation, render, tests/

crates/nsh-render-component/src/
  control.rs          HostProp::parse (paused, frameRate, renderScale)
                      and the physical-size/effective-scale helpers
  capture.rs          CaptureRequest (NSH_RENDER_CAPTURE/_AFTER)
  events.rs           forward_event (Business/Error/Stats)
  frame.rs            gated_frame_sink (liveness + FrameGate)
  pointer.rs          PointerAdapter (JS pointer command -> pointer/hover/
                      chord/capture input)
  keymap.rs           key/text/focus/pinch commands; DOM, Win32 and
                      portable key names -> Key + Modifiers
  pending.rs          PreSpawnQueue (bounded pre-spawn messages)

crates/nsh-render-linux/src/    lib.rs, host.rs, widget.rs, presenter.rs,
                                input.rs, mailbox.rs, capture.rs, cpu.rs,
                                capabilities.rs (GSK/GDK DMA-BUF checks),
                                targets.rs (stage 2 CpuPixels + DMA-BUF pool)
crates/nsh-render-apple/src/    lib.rs, iosurface.rs, targets.rs, mailbox.rs,
                                cpu.rs, capture.rs (shared by macOS and iOS;
                                empty off Apple targets)
crates/nsh-render-macos/src/    lib.rs, host.rs, view.rs, presenter.rs,
                                capture.rs, input.rs, clock.rs
crates/nsh-render-ios/src/      lib.rs (empty off iOS; pure input.rs unit-tested
                                on every host), host.rs, view.rs, presenter.rs,
                                clock.rs, capture.rs, input.rs
crates/nsh-render-windows/src/  lib.rs, host.rs, targets.rs, presenter/{mod,stages,shared,readback}.rs,
                                composed.rs, clock.rs, capture.rs
crates/nsh-render-web/src/      lib.rs (crate documentation, re-exports;
                                empty off wasm32)
                                options.rs (WebOptions: the frame pool
                                depth and device-recovery bounds that
                                WebSceneRuntime::request_with takes; the
                                range check runs off wasm32)
                                targets.rs (WebTargetPool policy: one
                                host-owned <canvas> per GPU source or an
                                RGBA8 buffer for a CPU source, target
                                extent and stats helpers)
                                targets/wasm.rs (browser canvas registry,
                                WebTargetPool and its leases) and
                                targets/tests.rs (host policy tests)
                                canvas_surface.rs (CanvasSurface: the
                                WebGPU <canvas> surface on the shared
                                device, 4x MSAA resolve, presentation and
                                capture)
                                borrow.rs (re-entrancy-safe RefCell borrow
                                helper for rAF ticks)
                                png.rs (portable RGBA PNG encoder with
                                premultiplied/opaque alpha handling)
                                presenter.rs (WebPresenter: attach and
                                attach_erased, rAF clock, visibility, resize,
                                scale, rate cap, shutdown, PNG-bytes
                                presentation, queued capture)
                                components.rs (Components: the source table
                                and finish; RenderHost: the TSX-mounted
                                class, props, pointer/key/text/focus/pinch
                                input, pre-start replay, events)
                                recovery.rs (the pure device-recovery policy
                                and phase, shared with the host tests)
                                runtime.rs (renderer feature: WebSceneRuntime,
                                PlainWebScene, the per-view worker, readback
                                slots, WebGPU picking, stats, lazy acquisition
                                and device.lost recovery)
```

## Frame sources

`nsh-render` has two halves. The first is a renderer of its own: the
neutral scene vocabulary, picking, and the backends that rasterise it
(`nsh-render-scene-wgpu`, `nsh-render-cpu`), driven by `nsh-render-wgpu`'s
device domain and workers. The second is a way to display frames, and the
renderer interface (`nsh-render-core/src/source.rs`) is its public
contract: a `Renderer` produces `nsh_render_core::Frame` values for a
view, and a platform host shows them. The scene vocabulary sits above the
interface and never leaks into it: a user who brings their own renderer
(Vulkan, Metal, a custom engine) implements the contract and never meets
a `Scene`, a `DrawId` or a `WgpuScene`. A platform crate
never names a backend type, so `register<S: Renderer>` and the host
structs are generic over the source alone.

### The two roles

- **The source** implements `Renderer`. It declares what it can deliver
  (`SourceCapabilities`) and who owns its clock (`FrameClock`), and it
  attaches one `SourceView` per view through `Renderer::attach`, which
  hands it a `ViewBinding`: the view's `FrameOutlet`, its event sink, its
  size and scale at attach, and — on a host that owns one — its stage 2
  `Targets` pool (`ViewBinding::targets`).
- **The host** owns the view, the presenter and — for a driven source —
  the clock. It asks for the capabilities before paying for a handoff,
  reports visibility, size and scale through the `SourceView` (state, not
  messages, so no control change can be lost to a full channel), forwards
  business updates through the attached view's `UpdateSink` when one
  exists, and drives the shutdown.

### The two clock owners

A source is either *driven* or *pushing*, declared by `Renderer::clock`:

- **Driven** — the platform ticks it. The wgpu backend is this: the macOS
  host arms one display link per visible view, the Windows host runs one
  clock thread per source paced on the compositor, and both call
  `Renderer::tick`; the source renders then. A driven source's own
  target pool is the production brake the backpressure rule below names,
  so it hands frames to `FrameOutlet::present`.
- **Pushing** — the renderer owns its loop. The host never ticks it: it is
  told visible/hidden, size and scale, and presents when it has a frame.
  It must not outrun the presenter: it takes a credit with
  `FrameOutlet::acquire` *before* producing a frame and hands both to
  `FrameOutlet::deliver`, so it is never more than `TARGET_SLOTS` frames
  ahead of what the presenter released. A host arms no clock for a pushing
  source.

A hidden or zero-sized view receives no work either way: the host reports
it through `SourceView::set_visible` and `SourceView::resize`, and a
source produces nothing for it.

A driven source also reports whether a tick would produce work:
`Renderer::needs_tick` (default `true`, the safe answer for a
bring-your-own renderer) and the `add_wake_listener` /
`remove_wake_listener` pair (default inert). The wgpu backend aggregates
its views' demand — dirty, continuous, a busy-deferred retry or a pending
readback — and the domain's clock delivers no tick to a viewport that
answers false. The macOS host pauses the view's display link while the
source is clean and resumes it on a main-queue wake; a source that does
not implement demand tracking keeps ticking exactly as before.

### Capabilities, not assumptions

A source declares which frame kinds it can produce on this platform and
view — `FrameKinds::READBACK`, `IOSURFACE`, `SHARED_TEXTURE` and
`DMA_BUF` (carried by `Frame::DmaBuf` on Linux) — plus its preferred `PresentMode`,
the preferred representation's `FrameFormat` and the frames' `ColorSpace`.
`SourceCapabilities::new` stores the set as given: a native GPU source
declares its platform's zero-copy kind, a CPU source declares `READBACK`,
and the declaration never lists a kind the source cannot produce. The host
asks before paying for a handoff; the ground truth of what a frame actually
took stays in `RenderStats.present_mode` and `readback_bytes`, so a source
is never mistaken for a path it did not take. The wgpu backend derives its
declaration from the granted target capabilities
(`WgpuDeviceDomain::frame_capabilities`).

### Backpressure and release

A source never produces a frame the presenter has not released. Every
frame travels in a `FrameDelivery` carrying a `FrameLease`, and the host
dropping the delivery — the macOS presenter's main-queue present call
ending, the Windows host replacing or consuming its newest frame — *is*
the release. A delivery can also carry a source-side release hook: the
wgpu worker uses it to hold an Apple target slot until the host drops the
delivery, so a coalesced or queued frame can never have its surface
rendered over before the layer took it. The macOS host additionally
retains the IOSurface before its frame sink returns, so a resize or
device recovery that drops the target pool cannot free a surface whose
delivery is still queued for the main thread. A driven source presents through `FrameOutlet::present`
without a credit check, because its own target pool already bounds
production to what the presenter released: the `TexturePool` handshake
(`mark_accepted` / `reject(retry)` and the fence rules) stays the model —
the Windows consumed fence, the Apple surface's in-use flag, the readback
completion. A pushing source has no such pool, so the outlet's credits
are its brake.

The delivery also carries the frame's identity, stamped by the outlet as
it is handed over: the serial is the outlet's per-view counter — the
delivery order, which the outlet observes by construction — and the
generation is the one last reported through
`FrameOutlet::set_generation` (the default 0 stands for a source with no
device to rebuild; the wgpu worker reports each fresh device generation
at the rebuild). A frame never numbers itself: `RenderFrame` is pixels
and an extent, and the gate's staleness rule is the library's
bookkeeping, not the source's. `FrameGate` drops what goes backwards, so
a frame from a superseded generation never reaches the presenter.

### Host-owned targets (stage 2)

Presentation memory ownership is inverted additively. A presenter that can
offer slots attaches a `Targets` pool on `ViewBinding::targets`; a source that
finds one acquires an `AcquiredTarget`, renders into the platform object from
`AcquiredTarget::handle` and submits a `TargetCompletion`. Everything else —
`FrameOutlet`, `Frame::Surface`/`Frame::Shared`, the credits and the mailbox —
stays as the stage 1 compatibility path.

- **Platform pools.** `nsh-render-apple`'s `AppleTargetPool` (shared by macOS
  and iOS) owns a generation of `IOSurface`s, maps one with `IOSurfaceLock`
  for a CPU source, and routes a submitted target through the same outlet the
  stage 1 presenter drains, so the coalescing mailbox and capture need no
  second path. A submitted target
  stays borrowed while it waits in the mailbox; the layer never blocks.
  `nsh-render-windows`'s `WindowsTargetPool` picks the generation's backing
  from the source's preferred presentation mode: D3D11 shared textures and two
  shared fences for a GPU source (the D3D12 worker opens the NT handles,
  signals `produced`, and the D3D11 host waits on the GPU before its copy and
  signals `consumed`), or pre-allocated RGBA8 `CpuPixels` slots for a CPU
  source (it writes the rows directly and the host uploads the slot with one
  synchronous `UpdateSubresource`). `nsh-render-linux`'s `LinuxTargetPool`
  offers RGBA8 `CpuPixels` slots for a CPU source and `TargetHandle::DmaBuf`
  slots for a DMA-BUF-capable GPU source; DMA-BUF slots are allocated with
  dynamically loaded `libgbm.so.1` on a DRM render node
  (display-advertised modifiers, linear fallback) or with `/dev/udmabuf` as
  the headless linear fallback, and submissions accept `TargetSync::Ready` or
  `TargetSync::SyncFd`, the pool validating the plane descriptors into a
  `DmaBufFrame` and forwarding any sync fd through the host's `FrameOutlet`.
- **Web pool.** `nsh-render-web`'s `WebTargetPool` backs the page's
  `nsh-render.surface` canvas, which NSH 0.9's `player.registerComponent`
  creates and a browser `IntersectionObserver` makes visible/hidden. A GPU
  source receives `TargetHandle::WebCanvas { surface_id }`, resolves it with
  the public `nsh_render_web::canvas_for_surface` and presents through a
  `wgpu::Surface` on the domain's shared `GPUDevice` — 4× MSAA resolved into
  the swap-chain texture, `readbackBytes` 0, `PresentMode::WebGpuCanvas`, and
  a capture copies the texture only when a command asks. A CPU source writes a
  reusable RGBA8 buffer that the pool puts on a 2D canvas with one
  `putImageData` (`PresentMode::Upload`). Without a `web.host` module the
  stage 1 `<Image>` + PNG `Blob` URL path is unchanged.
- **Worker adapter.** `nsh-render-wgpu` wraps the host's pool in `HostTargets`
  inside `PresentationPool::Host`. It caches one import per slot keyed by
  `(size, format, sample_count)`, drops the cache when `pool_generation`
  bumps, renders through a cached multisampled attachment and resolves into
  the host's single-sampled target. On Linux it imports host DMA-BUF planes
  into a `wgpu::Texture` through Vulkan external memory
  (`VK_EXT_external_memory_dma_buf` / `VK_KHR_external_memory_fd`), honoring
  DRM modifiers when `VK_EXT_image_drm_format_modifier` is enabled, with
  external acquire/release barriers and optional sync-fd completion.
  Completion is non-blocking: `queue.on_submitted_work_done` reports the
  flight off the render path and the lease returns on a later turn.
- **CPU direct write.** `nsh-render-cpu` writes `TargetHandle::CpuPixels`
  straight into the mapped slot at `padded_bytes_per_row` (`Bgra8` swaps red
  and blue in place), so a CPU source pays no upload and no intermediate
  allocation. It rejects a handle that is not CPU pixels, an HDR grant, an
  under-sized mapping and a source frame whose length is not exactly the
  granted extent (a stale frame from a shrink resize would shear rows).
  `examples/minimal-source` and `examples/vello-source` consume this path;
  without a host pool they keep the stage 1 `FrameOutlet` /
  `cpu::surface` / `cpu::shared` route.

### The content-driven layer above the interface

`Runtime` and `ViewHandle` live in `nsh-render-runtime` as the
content-driven layer: `spawn` creates one view's worker, `tick` drives the
shared clock and `update` carries the view's ordered updates.
`RuntimeSource` is the bridge every content-driven backend crosses: it
wraps a `Runtime` and a content factory, reports `FrameClock::Driven`, and
its `attach` spawns the worker, applies the binding's size and scale, and
returns the control channel plus the view's update sink. The facade's
`register_scene` and `register_wgpu_scene` build that bridge;
`register_renderer` takes a bare `Renderer` directly.

`AttachedView.updates` is the bridge's update channel, open to every
source: a source that returns a sink (`AttachedView::new(view)
.with_updates(sink)`) receives the view's props, commands and input in
order — the same stream the built-in renderer's scenes receive — and a
source that returns none (`AttachedView::new(view)`) has the host drop
them.

`Frame` is one variant per native presenter target: an opaque Apple
`SharedSurface` valid for the present call, a Windows `SharedFrame`
carrying the pool, slot and produced-fence value, or on Linux `Frame::DmaBuf`
(a validated `DmaBufFrame` of DMA-BUF plane descriptors/modifier/format and
an optional sync fd) or its portable `Frame::Readback` path (shown through
`GdkMemoryTexture`, with `presentMode` reported as `Readback` or `Upload`).
The wgpu backend on Linux produces `Frame::DmaBuf` by exporting a Vulkan image
through `VK_EXT_external_memory_dma_buf`/`VK_KHR_external_memory_fd` wrapped
back with `wgpu-hal` (a display-advertised tiled modifier when the device
supports `VK_EXT_image_drm_format_modifier` and the display advertises one,
else linear), attaches an explicit `SYNC_FD` from an external signal
semaphore when `VK_KHR_external_semaphore_fd` is available, and falls back to
its CPU-readback pool when the device cannot export. The Linux presenter
imports a `Frame::DmaBuf` as a `GdkDmabufTexture` when the GSK renderer and
display formats support it (`presentMode` `DmaBuf`, `readbackBytes` 0),
attaching the frame's sync fd to each plane with
`DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (or polling it with a bounded timeout when
the ioctl is unavailable). The CPU-pixel
variant (`Readback`) exists on the web, on Linux, and under the
`readback-frames` feature (tests and the software backend); Apple and Windows
production builds drop it unless that test feature is enabled, and a GPU
source there that cannot export reports `FEATURE_UNAVAILABLE` instead of
falling back.

A stage 1 CPU source does not construct a platform frame itself: it calls the
framework's helper — `nsh_render::cpu::surface` on Apple,
`nsh_render::cpu::shared` on Windows, `nsh_render::cpu::frame` on Linux —
which uploads the pixels once and returns the frame. The presenter
reports that copy as `PresentMode::Upload` with `readbackBytes` set to the
frame's bytes; a GPU source's frame reports `iosurface`/`sharedTexture`/`dmaBuf`
with `readbackBytes` 0 (or `Readback` when the Linux wgpu backend falls back
to CPU readback). A CPU source
attached to a stage 2 host pool skips the helper and writes
`TargetHandle::CpuPixels` directly (see *Host-owned targets* above), so no
upload happens at all.

### Bringing your own renderer

A Vulkan, Metal or custom-engine user, step by step:

1. Implement `Renderer` for the engine: `capabilities` — a GPU engine
   declares its platform's zero-copy kind (`SourceCapabilities::iosurface()`
   or `shared_texture()`); a CPU engine declares
   `SourceCapabilities::readback()` and uses the framework's upload helper —
   plus `clock` (`Pushing` for an engine with its own loop, `Driven` to be
   ticked) and `attach` — the three required methods. `id` stays at its
   default, a process-wide counter, because the label is diagnostics only.
2. In `attach`, retarget the engine at the view: keep the binding's
   `outlet`, `size` and `scale`, and return
   `AttachedView::new(view).with_updates(sink)` to receive the view's
   props, commands and input, or `AttachedView::new(view)` to have the
   host drop them. The view implements the three required `SourceView`
   methods — `set_visible`, `resize` and `shutdown`, the ones that gate
   production — and may override the defaulted refinements
   (`set_continuous`, `set_frame_rate`, `set_scale_factor`) when its loop
   has a use for them.
3. Per frame: wait until the view is visible and non-empty, take a credit
   with `outlet.acquire()` (skip, coalesce or wait when it returns
   `None`), render, and hand both to `outlet.deliver`. A driven source
   renders on `tick` instead and presents with `outlet.present`.
4. Register it in the crate's one `components!` body:
   `nsh_render::register_renderer(components, name, source)`, with the body
   taking `&nsh_render::Components`. On the web the crate's
   `#[native_module]` calls `__nsh_render_components_web(registry)`, the
   entry the macro stamps, so the same registration reaches the
   `RenderHost` class.

In one screen, the complete minimum a Vulkan application writes
(`examples/minimal-source` is the runnable form, trading the Vulkan
engine for a CPU gradient loop):

```rust
use std::sync::Arc;
use nsh_render::{
    AttachedView, Frame, FrameClock, Renderer, PhysicalSize, RenderFrame,
    SourceCapabilities, SourceView, ViewBinding,
};

struct Vulkan; // the engine the application already owns

impl Renderer for Vulkan {
    fn capabilities(&self) -> SourceCapabilities { SourceCapabilities::default() }
    fn clock(&self) -> FrameClock { FrameClock::Pushing }
    fn attach(&self, binding: ViewBinding) -> AttachedView {
        AttachedView::new(VulkanView::retarget(binding)) // the loop owns the rest
    }
}

struct VulkanView;

impl SourceView for VulkanView {
    fn set_visible(&self, visible: bool) { /* pause the loop */ }
    fn resize(&self, size: PhysicalSize) { /* rebuild the target */ }
    fn shutdown(&self) { /* stop producing for this view */ }
}

nsh_render::components!(fn register(components: &nsh_render::Components) {
    nsh_render::register_renderer(components, "app.viewport", Vulkan);
});
```

And the loop, inside the engine:

```rust
let Some(lease) = outlet.acquire() else { continue }; // backpressure
let pixels = engine.render(size);
// A CPU engine uses the framework's one upload; a GPU engine hands over its
// own Frame::Surface (macOS) or Frame::Shared over its TexturePool (Windows).
let frame = nsh_render::cpu::shared(size, &pixels)?; // macOS: cpu::surface
outlet.deliver(lease, frame);
```

Six methods, two structs, one registration. No serial, no generation, no
id, no platform cfg.

The interface is proven without a GPU backend
(`crates/nsh-render-component/tests/renderer.rs`): a driven and a
pushing source depending on nothing but the contract produce CPU frames
through the same gated sink the platform hosts build, exercising
capabilities, backpressure, release, hidden views, resize and both clock
modes; a `RuntimeSource`-wrapped `CpuRuntime` reaches the host through the same
interface in `crates/nsh-render-cpu/src/runtime/tests.rs`.

Two runnable examples implement the interface over renderers they own:
`examples/vello-source` draws a vector scene with `vello_cpu` on the CPU,
and `examples/vulkan-source` owns a Vulkan instance and device and draws an
offscreen image. On macOS it renders into an `IOSurface` imported through
`VK_EXT_metal_objects` and delivers `Frame::Surface`; on Windows it exports
the image as a shared D3D12 resource and delivers `Frame::Shared` over its
own `TexturePool`, with exported D3D12 fences ordering the two devices; on
Linux it exports the image through `VK_EXT_external_memory_dma_buf` /
`VK_KHR_external_memory_fd` using display-advertised DRM modifiers with a
linear fallback (attaching an explicit `SYNC_FD` when supported) and
delivers `Frame::DmaBuf`, using the slot release/present hooks of
`FrameOutlet::deliver_with_hooks` to keep the confirmed slot protected
while a frame is in flight. When the host attaches a
Stage 2 pool it instead imports the host's target: `IOSurface` on macOS
(`VK_EXT_metal_objects`, reporting `TargetSync::Ready`), shared D3D12
texture plus a timeline semaphore imported from the host's produced fence on
Windows (reporting `TargetCompletion::fence`), or on Linux
`TargetHandle::DmaBuf` planes imported with `VK_KHR_external_memory_fd`
(`DMA_BUF_EXT`) into an explicit DRM-modifier/linear Vulkan image with
release/acquire barriers (reporting `TargetSync::SyncFd` when external signal
semaphores are supported, else `TargetSync::Ready`), from a generation-keyed
import cache. Those are the GPU shapes with no CPU copy.

Linux explicit sync-fd handoff (`Frame::DmaBuf` with sync fd, GTK import and
wgpu producer), Linux Stage 2 DMA-BUF targets (`TargetHandle::DmaBuf`,
`TargetSync::SyncFd`, `libgbm.so.1`/`/dev/udmabuf` pool, `HostTargets` import)
and `vulkan-source` Linux DMA-BUF export/Stage 2 import have landed; real
GPU Wayland/X11 compositor validation remains the final hardware-only check
beyond headless Xvfb + lavapipe CI. Deliberately not in version 1: wide-gamut color spaces beyond
extended linear sRGB,
and per-view capability renegotiation after attach. HDR
(`Rgba16Float`, extended linear sRGB), MSAA, premultiplied alpha and
`renderScale` are supported where the presenter and adapter carry them.

### Platform notes

The Objective-C view class cannot be generic (`define_class!` does not
support generic types), so `NativeRenderView` holds the attached view's
`Arc<dyn SourceView>` and `Option<UpdateSink>` plus an erased
`ClockControl`; `Clock<S>` is generic over the source and arms its
display link only for a driven one. The Windows host attaches on the
first `draw` — the first moment the host adapter's LUID is knowable —
queues control messages and updates in the bounded pre-attach queue until
then, and runs its clock thread only for a driven source.

The Linux host (`nsh-render-linux`) is the GTK 4 native component: its
`RenderWidget` is a leaf GTK widget placed by `NshView` at the view's frame,
its presenter hops worker frames to the GTK main context through a
coalescing mailbox, wraps each `RenderFrame` in a `GdkMemoryTexture` and
snapshots it, and reports `PresentMode::Readback` for a GPU readback or
`Upload` for a CPU source's `cpu::frame`. A `Frame::DmaBuf` is imported as a
`GdkDmabufTexture` when the GSK renderer supports DMA-BUF compositing and the
display advertises its fourcc/modifier (preferring the opaque fourcc for
opaque frames); the duplicated descriptors and the delivery's slot hold stay
alive in the texture's release callback until GTK finalizes the texture, the
frame reports `DmaBuf` with `readbackBytes` 0, and capture downloads through
`GdkTextureDownloader` in explicit `R8g8b8a8`/`R8g8b8x8`. A frame's sync fd is
attached to each plane with `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`, falling back to
polling the fd with a bounded timeout when the ioctl is unavailable. A
rejected import or format reports a capability error once, leaves the previous
frame displayed and negotiates an RGBA8/BGRA8 format fallback on the source
before falling back to CPU readback; a wgpu worker rebuilds its pool on the
readback plan. A driven source is ticked from the widget's frame clock while
mapped and visible; a clean source (`needs_tick() == false`) stops that
callback and a wake listener schedules an idle callback to re-arm it. GTK
event controllers forward pointer, scroll, key, focus, text/IME, pen
pressure/tilt, pinch/rotate and multi-touch input; mouse button chords and
pen/touch edge cases are read from a legacy controller, key presses reach the
portable `Key` path before the `IMMulticontext` filter, and printable keys
commit text only when the IM context did not consume them. The Linux wgpu
target pool prefers a Vulkan-exported DMA-BUF (`Frame::DmaBuf`,
`readbackBytes` 0) when the device supports external memory export — using a
display-advertised DRM modifier when `VK_EXT_image_drm_format_modifier` is
available, else linear — and attaches an explicit sync fd when external
semaphore export is supported; otherwise it uses the portable CPU-readback
pool (`readbackBytes` reports the copy). `LinuxTargetPool` provides the stage 2
backings: `CpuPixels` slots for CPU sources and `TargetHandle::DmaBuf` slots
allocated through dynamically loaded `libgbm.so.1` on a DRM render node
(display-advertised modifiers) or `/dev/udmabuf` (linear headless fallback),
accepting `TargetSync::Ready` or `TargetSync::SyncFd`.

The Linux CI job runs with a software adapter (lavapipe) opt-in: production
defaults refuse CPU adapters, `WgpuOptions::allow_software_adapter` (or
`NSH_RENDER_ALLOW_SOFTWARE=1` for a whole process) allows one for headless
tests and diagnostics, and `scripts/smoke-linux.sh` enables it automatically
for `dcc-demo` when the machine has no `/dev/dri/renderD*` node (other demos
opt in with `SMOKE_ALLOW_SOFTWARE=1`). Real AMD/Intel/NVIDIA GPU Wayland/X11
compositor validation remains the final hardware-only check beyond this
headless CI.

The web host keeps the same shape on one thread. Its presenter arms the
`requestAnimationFrame` loop only while the page is visible, the element is
reported intersecting and the physical size is non-empty, and applies the
frame-rate cap by skipping too-early ticks — a rAF callback cannot be
re-paced, so there is no rate-listener wiring. Page visibility is observed
inside the crate (`document.visibilitychange`). With a `web.host`, the page's
`nsh-render.surface` component (`ts/web-host.js`) drives element visibility
with a browser `IntersectionObserver` and the presenter uses the host-owned
canvas; without one, the helper polls `ViewRef.measure` against `windowSize`
and calls `set_intersecting`, and the stage 1 `<Image>` + PNG `Blob` URL
fallback presents the frames. The whole crate runs on the browser's main thread, so
its `Send`/`Sync` impls are unsafe declarations over wgpu's web handles,
which are `!Send` (the same justification as the macOS main-thread
presenter). `WebSceneRuntime` serves its views from one device per runtime
instance — each viewport requests its own, there is no shared device domain —
stamps the outlet generation per submit, and answers picks from the
renderer's on-demand id and auxiliary passes through pooled staging buffers,
gated by the device generation. It may be built synchronously
(`WebSceneRuntime::lazy`): the
device is requested on the first attach or tick, and the views buffer their
updates, size and scale until it answers, so `register_scene` works on wasm
as it does natively (the facade wraps the scene in `PlainWebScene`, whose
`advance` is inert). A `device.lost` starts the same bounded recovery the
native workers run: the loss is reported as `ERR_NSH_RENDER_DEVICE_LOST`, the
device is re-requested with an exponential backoff, the fresh generation is
stamped on the outlet (a map callback from a superseded generation is dropped
unread), every view is marked dirty, and `deviceRecovered` is emitted — or
`ERR_NSH_RENDER_RECOVERY_EXHAUSTED` when the budget is spent. `force_device_lost`
destroys the device, which drives that same path through the browser's
`device.lost` promise.

Registration on the web follows the same seam. The app's `components!` body
fills `nsh_render_web::Components`, the crate's `#[native_module]` calls the
macro's web entry (which installs `RenderHost` in the UI set and publishes
the sources), and `ts/render-component.ts` constructs one class per mounted
view. The helper mounts an outer `<View>` whose child is the page's
`nsh-render.surface` canvas when a `web.host` registered it, and the stage 1
`<Image>` otherwise. It pushes the declared props through `setProp` (the class
interprets `paused` and `frameRate` and forwards the rest), reports CSS size
and reactive `pixelRatio()` through `resize`, polls intersection with `measure`
against `windowSize` when the surface component is absent, and forwards
pointer, wheel, key, text, focus and pinch commands through the same component
rules the Windows host takes. A source that returned no update channel has the
input dropped, as on the native hosts; the class replays its bounded pre-start
queue once `start` attaches the source.

## Scene vocabulary

An application scene implements `nsh_render_scene::Scene`: `update`
receives the same ordered updates the runtime delivers, and `frame`
describes one frame as a draw list — a clear colour, a camera, one
directional light, meshes with a flat or lambert material, and line
segments. Math crosses as plain `[[f32; 4]; 4]` and `[f32; 3]` arrays, so
the module names no rendering API, no GPU object and no platform.

Two implementations prove the interface. `nsh-render-scene-wgpu` records the
list on wgpu — one pipeline per shading mode, a line pipeline, a depth
buffer, per-draw storage records and an id-keyed per-generation mesh cache,
with consecutive same-mesh draws collapsed into instanced calls — and
builds on native and wasm alike; `nsh-render-cpu` rasterises it on the CPU
into `Frame::Readback`. Both agree on the semantics the vocabulary
promises: premultiplied output, a depth-tested mesh pass, lines after
meshes, no back-face culling. `nsh_render_wgpu::NeutralScene` adapts any
`Scene` to the wgpu worker, and the facade's `register_scene` wraps an
application scene in it; a scene with business events (a click selects a
draw) queues them for `Scene::take_events`.

In one screen, the complete minimum a scene application writes:

```rust
use nsh_render::prelude::*;
use nsh_render::scene::Frame;

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0],
];

struct Viewport { cube: Mesh, camera: [[f32; 4]; 4] }

impl Scene for Viewport {
    fn frame(&mut self, view: &View, frame: &mut Frame) -> Result<(), RenderError> {
        frame.clear([0.05, 0.05, 0.07, 1.0]);
        frame.set_camera(self.camera);
        frame.draw(&self.cube, &Material {
            base_color: [0.9, 0.45, 0.2, 1.0],
            shading: Shading::Lambert,
        }, IDENTITY);
        Ok(())
    }
}

nsh_render::components!(fn register(components: &nsh_render::Components) {
    nsh_render::register_scene(components, "app.viewport",
        RenderOptions::default(), Viewport::new);
});
```

### Picking

A scene draws, and asks the frame which draw is under a position.
`Frame::draw` returns the mesh's `DrawId` — dense from 0 in draw order and
valid for that frame only; `draw_lines` returns none because line segments
are not pickable. `Frame::pick(position)` records a point pick in logical
points of the view and returns the `PickId` the frame assigned — drawn from
a per-view monotonic counter the worker seeds into each frame, so the scene
never allocates or correlates request ids itself — and the runtime answers
it exactly once by calling `Scene::picked(PickResult)` on the render worker,
echoing id and position. The scene is the
consumer of a pick, so there is deliberately no `RenderEvent` variant: a
JS-facing event would change the host wire protocol, and a scene that wants
to tell its application about a selection queues a business event as it
always has.

`Frame::pick_hover(position)` records the frame's one hover pick: calling it
again in the same frame updates that pick's position and returns the same
id, so a coalesced pointer still gets exactly one answer. `Frame::pick_box`
records a rectangle and answers with every covered draw in
`PickResult::draws`, deduplicated and sorted. `Frame::pick_query` takes a
`PickQuery` for the general case: a `PickKind`, a `PickChannels` set
(`id`, `depth`, `normal`, `uv`) and an optional application camera-generation
tag that the answer echoes. `Mesh::with_uvs` adds per-vertex texture
coordinates without changing `Mesh::new`; a mesh without UVs answers
`[0.0, 0.0]`. `SelectionCoordinator` is the small multi-viewport arbitration
helper an application keeps beside its scenes: `begin(viewport)` mints a
token that supersedes older in-flight selections and `resolve(token)` accepts
only the newest, so a stale answer cannot overwrite a newer selection.

`PickResult::draw` is `None` when nothing is under the position, when the
position is outside the view, and when the view could not draw a frame
(hidden or zero-sized) — a backend that cannot build its id buffer still
answers `None`, and a software view that cannot draw still asks the scene
for the one frame that records the pick. An answer is dropped, not
delivered, when the view's device generation changed since the frame that
owed it, the same staleness rule `FrameGate` applies to frames.

The id pass runs only for a frame that owes at least one pick.
`nsh-render-cpu` rasterises the draw list a second time into a `u32` id
buffer with the same triangle rasteriser and strict depth test, samples the
requested texels, and allocates that buffer only when the frame owes a
pick. The auxiliary depth/normal/UV channels are rasterised in the same
pass, into buffers allocated only for the channels the frame requested.
`nsh-render-scene-wgpu` renders an `R32Uint` id target, created on
demand, depth-tested against the colour pass's depth buffer with `Equal`
and no depth writes, so exactly the surface the colour pass kept writes an
id; when the colour pass is multisampled the id pass instead owns a
single-sample depth and draws forward under `Less`, keeping the same tie
semantics. The auxiliary channels get one `R32Float` depth, `Rgba8Unorm`
normal and `Rg32Float` UV target, each created only when a frame requests it
and each tested `Equal` against the winning depth (the colour depth at one
sample, the id pass's one-sample depth under MSAA). `nsh-render-wgpu` copies
the one texel each point channel needs, or the rectangle a box needs, through
the existing `TexelReadbackService` (`WgpuTarget::readback`), accumulates the
channels into one answer, and delivers it from the worker's per-turn device
poll. The web runtime records the same copies into its frame's encoder,
draws from a pooled staging buffer, and folds the mapped bytes back into the
answer on the browser's `mapAsync` callback, gated by the device generation.
The pick targets request `COPY_SRC` because they are read back. An IOSurface
target and a shared texture (the destination the host shows) do not request
it, because nothing copies them; the CPU-readback presenter's targets do,
because the presenter copies every frame, and so does the private render
texture of a copy-mode shared frame, which is copied into the shared texture
in the frame's own submission. `copy_source` stays a truthful capability
statement: the platform can copy, and each pool asks for the usage it
actually needs.

Deliberately absent: custom shaders, textures, blending and several
passes per frame. MSAA is a target capability rather than a scene
feature: the granted sample count belongs to the final target and the
scene renderer follows it, keeping the presentable surface at one sample
and the id pass on its own single-sample depth. These are rendering
features, not part of this interface: roadmap items 8-10 own the ones
already planned, and custom shaders stay the escape hatch's job. An
application that needs them today writes a `WgpuScene` and registers it
with `register_wgpu_scene`.

## GPU lifetime and ownership

A worker distinguishes four lifetimes:

1. **The scene** owns CPU application state and survives restarts.
2. **The device generation** is a domain-wide counter bumped on every device
   creation. `WgpuContext::generation` names it.
3. **`DeviceGeneration`** owns everything derived from one generation: the
   `TargetPool`, the `TexelReadbackService`, the `GpuProfiler` (timestamp
   query sets, resolve and staging buffers) and the `WgpuContext`, plus the
   completion channel. Its fields are declared in that order, and Rust drops
   fields in declaration order — so the Windows adopted D3D12 textures, the
   readback staging buffers and the profiler's device resources die before
   the device they belong to. Do not reorder those fields. Dropping the
   generation also cancels the context's background resource creations.
4. **The target pool** holds `TARGET_SLOTS` slots built for one `PoolPlan`
   (readback, IOSurface, shared texture or DMA-BUF). A slot is picked only
   when it is not in flight, no unpresented delivery holds it and the presenter
   released it: a readback slot is free once its completion was collected,
   an Apple surface once it is neither the slot the presenter last
   *confirmed* on screen (a merely queued delivery does not count) nor
   `IOSurfaceIsInUse`, a Windows shared slot once the host's consumed fence
   passed it.

The domain's typed resource cache is keyed by `(device generation, resource
id, revision)`. Creation runs with the cache mutex released and a per-key
in-flight value lets concurrent viewports wait for the one resource they
asked for, so a shader compile never serialises unrelated resources. An
optional memory budget evicts the least recently used unreferenced entries;
an entry a live frame holds is never evicted. `shared_resource_async` moves
a creation to a bounded background pool, stamps it with its generation and
discards it when that generation is superseded or its context is cancelled.
`reload_resource` and `create_shader_checked` capture validation in a
`push_error_scope`/`pop` pair: invalid WGSL is one `RenderEvent::Error`
and the previous valid revision stays cached, never a device-loss restart.

One worker turn snapshots the target extent once. If the host resized since
the pool was built, the turn rebuilds the pool only when no slot is in
flight; otherwise it keeps the tick owed and retries on the completion poll.
Drawing into the old extent's slots while the scene builds a depth buffer for
the new one would attach mismatched attachments — a validation failure — so a
resize during a busy pool defers a frame instead.

A device can be lost between recording a frame and submitting it, or between
a map completing and the worker reading it. The worker checks the domain's
loss notice before submitting, and the readback and profiler services drop
pending work when the generation is lost instead of submitting into or
reading from buffers that went with the device; the map registration and
read paths also catch the validation panic as a backstop. A resource the
scene creates while the device is already gone reports an uncaptured wgpu
validation error; the shared device logs it instead of letting wgpu's default
handler panic the worker, and the loss check after recording restarts the
generation. Either way the generation is about to be dropped, so no result
crosses to the new one.

A restart reports the cause as an `error`, drops the `DeviceGeneration`
(which drops buffers, fences and textures and closes the completion channel,
so late callbacks go nowhere), backs off, acquires the domain's device,
reports the fresh generation to the view's outlet
(`FrameOutlet::set_generation`), calls the scene's `teardown`/`setup` and
reports `deviceReady` (first generation) or `deviceRecovered`.

## Control plane and data plane

`ViewportControl` is the single shared state for visibility, continuous
mode, the frame-rate cap, the target size and the scale factor. The handle
writes it; the worker and the domain clock read it. These changes are never
messages and cannot be lost to a full update channel.

The bounded update channel carries ordered business updates (`Update`),
ticks (`Tick`, droppable — the worker folds them into one frame and the
domain counts full-channel tick drops) and resets (`Reset`, sent with a
non-blocking `try_send`). A reset the full channel cannot take travels on the
control plane instead: it advances a reset epoch and is applied before the
channel is drained, so it is neither lost nor reordered and the caller never
blocks. Shutdown is an atomic flag plus a best-effort wake: the flag is the
truth.

## Wire protocol

The native-component protocol is a live contract with the app's TSX code;
`nsh-render-core/src/protocol.rs` is its single owner.

Events: `deviceReady`, `deviceRecovered`, `targetChanged`,
`overloadRecovered`, `frameStats`, `captureReady`, `error`.
Props interpreted by the host: `paused`, `frameRate`, `renderScale`.
Commands the host interprets: `reset`, `recover`, `capture` (they are the
`HOST_COMMANDS` list in `protocol.rs`; every other command and input is
forwarded to the scene). A capture asks an idle/on-demand source for a
frame through the non-destructive `SourceView::request_frame` hook (never
triggering a device rebuild) and answers with one `captureReady` carrying
PNG bytes or the written path.
`renderScale` is clamped to `0.25..=2.0`; the physical extent is
`round(logical × display_scale × render_scale)` and the effective scale a
scene sees is the same product, so picking stays pixel-exact.

The Windows and web hosts interpret the input-command family they share
with the TSX side: `pointer` (moves with or without a button, enter/leave,
chords, pressure/tilt and capture), `key` (a DOM `code`, Win32 name or portable
key), `text` (an input method's commit, preedit and cancel), `focus` and
`pinch`. `nsh-render-component` owns the state machine and the portable
keymap, so both hosts turn the same payload into the same contract input.
The web host's `scroll` passes the DOM wheel's precise flag and modifiers
through instead of hardcoding them.

Error codes: `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`,
`ERR_NSH_RENDER_INVALID_OPERATION`, `ERR_NSH_QUOTA_EXCEEDED`,
`ERR_NSH_RENDER_DEVICE_LOST`, `ERR_NSH_RENDER_RECOVERY_EXHAUSTED`,
`ERR_NSH_RENDER_READBACK_{TOO_LARGE,OUT_OF_BOUNDS,UNSUPPORTED_FORMAT}`,
`ERR_NSH_RENDER_FORCED_FAILURE`.

`frameStats` keys: `submitted`, `displayed`, `coalesced`, `ticks`,
`rendered`, `skippedInvisible`, `skippedCapped`, `skippedBusy`,
`tickTimestamp`, `tickInterval`, `effectiveRate`, `presentMode`,
`generation`, `targetWidth`, `targetHeight`, `targetBytes`, `poolSlots`,
`poolInFlight`, `presentSkipped`, `presentSkippedNotReady`,
`presentSkippedCompositor`, `readbackBytes`, `sceneReadbackBytes`,
`cacheBytes`, `updateMs`, `updateMsMax`, `encodeMs`, `encodeMsMax`,
`encodeMsP95`, `gpuMs`, `gpuMsMax`, `gpuMsP95`, `presentMs`,
`presentMsMax`, `presentMsP95`, `slotCycleMs`, `slotCycleMsMax`,
`renderScale`. `readbackBytes` is the
presentation copy (0 on a zero-copy path); `sceneReadbackBytes` counts the
scene's own pick and auxiliary copies. `presentMode` is `iosurface`,
`sharedTexture`, `dmaBuf`, `webgpuCanvas`, `upload` or `readback`; the target
format is
BGRA8/RGBA8 for SDR and `Rgba16Float` (8 bytes per texel) for HDR.

## Statistics semantics

- `ticks` counts vsync ticks received; `rendered` the frames those ticks
  produced; `skippedInvisible`/`skippedCapped`/`skippedBusy` the ticks that
  produced none, by reason.
- `submitted` and `rendered` advance together today: every frame a tick
  renders is submitted in the same turn. They stay separate for a future
  non-tick submission.
- `displayed` counts hand-offs to the platform presenter, not frames the
  compositor painted: on Windows a newer frame may replace an undrawn one
  before the next paint.
- `coalesced` counts updates the update queue folded because a newer write
  to the same state superseded them.
- `*_ms` timings are averages and maxima over the last completed one-second
  diagnostic window — the same window the `pacing` log line describes. Each
  phase also keeps a bounded, allocation-free sample ring for the `p95`
  (and, in the pacing log, `p50`/`p99`) percentiles. `gpu*` values come from
  the adapter's timestamp queries and stay zero when it grants no timestamp
  feature; profiling is opportunistic and never fails device creation.
- `cacheBytes` is the shared revisioned resource cache's tracked size across
  the domain; entries a caller still holds are never evicted to meet a
  configured budget.
- A worker-backed source emits one authoritative `frameStats` per
  presented frame, plus the once-per-second diagnostic snapshot that
  reports an idle viewport's decaying rate. On macOS the presenter emits
  only for a source whose `Renderer::reports_frame_stats` is false, so a
  frame is not serialized three times on its way to the screen.

## Platform differences

- **macOS**: each visible view arms its own `NSView.displayLink`; the domain
  de-duplicates the callbacks of one vsync and fans one tick out to the
  visible workers that need one. Hiding a view (hidden, minimized,
  occluded, off screen, zero sized) stops its link and reports the viewport
  invisible; a visible but clean source pauses its link until a wake
  listener fires. Frames reach the layer through a coalescing main-queue
  mailbox: the worker posts the newest delivery and returns, a superseded
  delivery drops (and releases its slot) at once, and the component drains
  the mailbox on teardown. The slot the layer last confirmed on screen stays
  out of the pool until a newer frame's presenter confirms it took that
  frame, so a queued-but-unpresented delivery never lets the worker
  overwrite the surface still displayed. The layer is opaque for an opaque
  target and
  asks for extended dynamic range for an HDR one; `renderScale` multiplies
  the physical extent and the effective scale together. Input is native:
  mouse and pen transitions, hover, scroll, magnification, rotation,
  modifier keys, key transitions and — through `NSTextInputClient` — an
  input method's committed and marked text all become contract input.
  AppKit's indirect trackpad touches arrive as touch pointers with one
  `PointerId` per contact.
- **iOS**: the presenter (`crates/nsh-render-ios`) shares `nsh-render-apple`
  with macOS and shows host-owned `IOSurface`s through a UIKit `UIView`'s
  `CALayer.contents`. Each view has its own `CADisplayLink`, created from the
  view's window screen when it has one (so an external display ticks at its own
  rate) with the ProMotion range and an 80 Hz floor. Scene and application
  lifecycle notifications pause the link and report the viewport hidden at once
  on resign-active or background; while the view is in a scene only its own
  scene's notifications count, and without a scene the application's do. The
  layer is opaque for an opaque target and asks for extended dynamic range for
  an HDR one (the iOS 26 `preferredDynamicRange` constants are resolved
  dynamically; iOS 17–18 uses `wantsExtendedDynamicRangeContent`). Links also
  pause when the source is clean. Input is native: direct touches, Apple Pencil
  pressure and normalized tilt (`-1..1`), pinch, hover, indirect scroll and
  hardware `UIKey` presses, with unhandled presses forwarded to the responder
  chain; indirect pointers map to the mouse on `PointerId(0)` with button masks
  and pointer capture for mouse and pencil drags. Capture uses the shared
  IOSurface path plus a UIKit layer-tree capture with the target's alpha mode
  applied.
- **Linux**: GTK 4 (through `nsh-platform-linux`) is the host toolkit; the
  presenter shows `Frame::Readback` through `GdkMemoryTexture` (`Readback` for
  a GPU source, `Upload` for a CPU source) and imports `Frame::DmaBuf` through
  `GdkDmabufTexture` (`DmaBuf`) after checking the GSK renderer and
  `GdkDmabufFormats`, attaching a frame's sync fd with
  `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (poll fallback) and negotiating an
  RGBA8/BGRA8 format fallback before CPU readback. The CI Linux job installs
  the GTK 4 / graphics development packages and runs the portable verification
  suite under `xvfb-run -a`, including `nsh-render-linux`'s tests, then runs
  the wgpu/Vulkan test suites under Xvfb with lavapipe and
  `--test-threads=1`; `scripts/smoke-linux.sh` runs any of the four examples'
  Linux host through the dev server with `NSH_RENDER_CAPTURE` (under
  `xvfb-run -a` when no display is set), enabling
  `NSH_RENDER_ALLOW_SOFTWARE=1` automatically for `dcc-demo` when no
  `/dev/dri/renderD*` node exists (other demos opt in with
  `SMOKE_ALLOW_SOFTWARE=1`). The wgpu backend exports DMA-BUF targets through
  Vulkan external memory (display-advertised DRM modifiers with linear
  fallback, explicit sync-fd when exportable) and falls back to CPU readback;
  Stage 2 `LinuxTargetPool` provides both `CpuPixels` and `TargetHandle::DmaBuf`
  slots (`libgbm.so.1` or `/dev/udmabuf`), imported by `HostTargets` and
  `vulkan-source`. Real Linux GPU Wayland/X11 compositor validation remains
  the final hardware-only check beyond headless Xvfb + lavapipe CI.
- **Windows**: the host gives a component no visibility callback. One clock
  thread per device domain paces on `DwmFlush` and ticks while any viewport
  of the domain painted within the last 500 ms. Visibility is therefore a
  **domain-wide paint gate**, not per-view: a covered viewport of a painting
  domain can still receive ticks. Per-view visibility needs a host callback
  and is future work; the copy-ready upstream patch specification is in
  [upstream-nsh-windows.md](design/upstream-nsh-windows.md).
- **Windows**: the wgpu backend's default is `wgpu::Backends::DX12`. The
  composition presenter opens shared textures through its D3D11/D2D device,
  and only a D3D12 texture can be shared with it, so the default never falls
  back to Vulkan. `WgpuOptions::backends` is the documented escape hatch;
  applications that never name `WgpuOptions` get the policy through
  `register_scene` and `RenderOptions`.
- Windows frames reach the screen through a shared D3D12 texture copied into
  a window-owned snapshot. The composed swap chain is premultiplied-alpha
  and cleared transparent before each draw, so a transparent viewport
  composites over the window; an HDR target uses a
  `R16G16B16A16_FLOAT` chain and shared texture with the extended-linear
  scRGB color space. A device that cannot share a texture, or a host on
  another adapter, is an explicit error: a native presenter has no CPU
  readback fallback. A capture copies the presenter's own snapshot texture
  into a one-shot D3D11 staging texture, so it needs no `readback-frames`
  build; an HDR (`Rgba16Float`) capture is not implemented and reports that
  rather than returning miscoloured bytes.

## Verification matrix

Run `scripts/verify.sh` for the full local matrix (format, clippy with
`-D warnings`, workspace tests, docs, the demo host, the facade feature
matrix, Windows, wasm and iOS cross-checks — the iOS checks skip cleanly
without Xcode's iOS SDK and both Rust targets — the demo wasm check, the
dependency-direction check — which also enforces that no platform or
component crate depends on the hosting contract, the scene vocabulary or a
backend — the comment-stripped vocabulary grep over the bridge contract,
and the no-features facade graph check). Every step logs under
`target/verify/` and any failure exits non-zero.
`scripts/verify.sh --quick` runs the host-only subset. The macOS CI job runs
the iOS simulator/device cross-checks (simulator and device clippy, simulator
tests clippy, the `readback-frames` feature check and simulator docs) plus the
Apple shared core and macOS host tests.

The worker's stress and regression suites run with the workspace tests on a
machine with a GPU adapter (macOS locally, Windows in CI, and Linux in CI
under Xvfb with lavapipe):
`crates/nsh-render-wgpu/src/worker/tests/{multi_viewport,resize_storm,loss_storm}.rs`
cover four viewports on one domain with independent controls, destroying one
while three continue, a domain-wide loss recovering every survivor, a
resize/scale/pick storm, rapid loss exhaustion and the `stable_for` budget
reset. On Linux, `crates/nsh-render-wgpu/tests/linux_dmabuf_stress.rs` adds
fast shared-domain tests for DMA-BUF format fallback with sibling isolation
and retained-delivery resize/wraparound/device-loss recovery, plus an ignored
3-viewport extended soak; `crates/nsh-render-linux/src/targets.rs` stresses
concurrent `resize()` against acquire/submit/drop-without-submit across
generations for CPU and DMA-BUF pools.
`crates/nsh-render-wgpu/tests/bench_regression.rs` keeps 1,000 and
10,000 built-in draws in one instanced call and under a per-draw CPU budget
(the `wp1_throughput` suite proves the id pass and mesh cache behind it). The
long soaks are opt-in:

```sh
cargo test -p nsh-render-wgpu --test soak -- --ignored
cargo test -p nsh-render-wgpu --test linux_dmabuf_stress -- --ignored
```

The Windows/macOS soak sustains three viewports through periodic resize,
pick, shared-cache churn and two device losses, asserting pool-slot,
cache-byte and generation bounds; the Linux soak sustains three viewports
through 200 ticks of resizes, shared-cache churn, retained deliveries and
periodic device losses. They are opt-in local jobs, not part of the scheduled
CI matrix. CI instead runs the not-ignored `linux_dmabuf_stress` tests with
the rest of the wgpu suite.

On a Windows machine:

```sh
cargo test -p nsh-render-wgpu -p nsh-render-component -p nsh-render-windows
NSH_RENDER_CAPTURE=... nsh run -v examples/dcc-demo
NSH_RENDER_NO_COMPOSE=1 NSH_RENDER_CAPTURE=... nsh run -v examples/dcc-demo
```

The neutral vocabulary has two backends, so its tests run without a window:

```sh
cargo test -p nsh-render-cpu --test golden            # committed golden image
cargo test -p nsh-render-wgpu --test neutral_parity   # both backends, same picture
```

On a machine with an unlocked GUI session (macOS):

```sh
scripts/smoke-macos.sh    # capture through a temporary .app; skips if locked
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo
```

On Linux (a display, or `xvfb-run -a` when none is set):

```sh
scripts/smoke-linux.sh [dcc-demo|minimal-source|vello-source|vulkan-source]
```

`smoke-linux.sh` starts the dev server, launches the example's Linux host with
`NSH_RENDER_CAPTURE`, waits for the PNG and stops both processes; it exits 2
when the `nsh` CLI or a display/Xvfb is unavailable. On a machine without a
GPU render node it sets `NSH_RENDER_ALLOW_SOFTWARE=1` for `dcc-demo`
automatically; set `SMOKE_ALLOW_SOFTWARE=1` for the other demos. The headless
CI path uses Xvfb + lavapipe and does not replace validating DMA-BUF import and
explicit sync-fd against a real AMD/Intel/NVIDIA Wayland or X11 compositor.

The web host is verified two ways: `scripts/verify.sh` compiles
`nsh-render-web` with `--no-default-features` on wasm32 — the presenter
and the component registry alone, proving the host builds with no built-in
renderer — and `scripts/smoke-web.sh` drives the demo in headless Chrome
over CDP and captures the page to `target/verify/smoke-web.png`. The
bare-source path packages with `nsh package --target web
examples/minimal-source`; its `web-host.js` provides the
`nsh-render.surface` canvas, so the packaged page presents the source through
that canvas, with the `<Image>` PNG path as the no-`web.host` fallback.

## Example crates

An example under `examples/` is an NSH application and a Rust crate at once.
`cargo check` sees only the crate: it does not know that the crate needs a
`#[native_module]` (the app contract), nor that the TSX has to import and
bundle. `scripts/check-apps.sh` runs `nsh check` and `nsh build` on all four
examples (`dcc-demo`, `minimal-source`, `vello-source`, `vulkan-source`),
and `scripts/verify.sh` calls it, so an app that would not start fails
before a push rather than at run time.

`components!` emits its registration entries for Linux, macOS, iOS, Windows and the web.
On any other target nothing uses the application's own items, and `clippy -D
warnings` reports them as dead code. An example whose contents are only
reachable through those entries gates the whole crate,
`#![cfg(any(target_os = "linux", target_os = "macos", target_os = "ios",
target_os = "windows", target_arch = "wasm32"))]`, the way the platform crates
do. The hosted Linux runner enforces the Linux entries and the macOS job
cross-checks the iOS entries; a Mac-only local run can miss that class of
break.

## Review checklist

- GPU pass resources belong to the scene (a `WgpuScene`) or to the neutral
  renderer; the final target belongs to `nsh-render-wgpu`'s present module;
  display-side resources belong to the platform host.
- Protocol strings live only in `nsh-render-core/src/protocol.rs` or
  `nsh-render-component`; other crates use the constants.
- Platform and component crates speak the contract only: a backend type
  (`WgpuDeviceDomain`, `WgpuHandle`, `SharedTexturePool`) must not appear
  there. The facade is the one place that pairs them.
- Platform hosts consume `Renderer` and nothing above it: the scene
  vocabulary (`Scene`, `DrawId`, `WgpuScene`) must not appear below the
  interface, and a bare source's host drops the business updates it has no
  update sink for.
- A pushing source takes a credit before producing (`FrameOutlet::acquire`)
  and a driven source's own target pool is its production brake; a hidden
  or zero-sized view receives no work from either.
- `nsh-render-scene/src/lib.rs` describes what to draw, never how: it must
  not mention wgpu, a platform, a GPU, pipelines, buffers or passes, and
  the draw list carries math as plain `[[f32; 4]; 4]` / `[f32; 3]` arrays.
  Clipping, rasterisation and shading belong to `nsh-render-scene-wgpu` and
  `nsh-render-cpu`. The two backends must agree on the semantics the
  vocabulary promises: premultiplied output, depth-tested meshes, lines
  after meshes, no back-face culling, and a pick answered exactly once
  (or dropped when the generation changed) from a `DrawId` of the frame
  that owed it. An id pass belongs to a frame that owes a pick and to no
  other.
- The control plane is lossless; the update plane is bounded and may drop
  (with the overload episode reported once).
- `DeviceGeneration` owns the pool, the texel readback service, the GPU
  profiler and the context, in that field order.
- Tests for a module live in `<module>/tests.rs` (or `worker/tests/` with
  shared support); a new pure rule gets a truth-table test.
- Every change runs `scripts/verify.sh`; a Windows-only change needs a
  Windows machine run, not just the cross-check.
