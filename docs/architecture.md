# Architecture

This document records the crate and module boundaries, the ownership rules
around the GPU, the wire protocol and the platform differences. It is the
reference the framework's reviews and tests assume.

## Crates and dependency direction

```text
applications
  └─> nsh-render (facade) ──┬─> nsh-render-core
                            ├─> nsh-render-wgpu
                            ├─> nsh-render-component
                            ├─> nsh-render-macos
                            ├─> nsh-render-windows
                            └─> nsh-render-web

vendor/nsh  (read-only upstream)
  └─ nsh-platform-macos / nsh-platform-windows
        └─ nsh-render-macos / nsh-render-windows

nsh-render-scene-wgpu ──> nsh-render-core
nsh-render-wgpu  ──> nsh-render-core, nsh-render-scene-wgpu
nsh-render-cpu   ──> nsh-render-core
nsh-render-component / nsh-render-macos / nsh-render-windows /
nsh-render-web ──> nsh-render-core only (and, on wasm32,
                  nsh-render-scene-wgpu)
```

- **`nsh-render`** is the user-facing facade and the only crate an
  application depends on. It re-exports the contract at its root and the
  enabled pieces under modules (`core`, `backend`, `wgpu`, `component`,
  `native`, `web`). It is the only crate that pairs a backend with a
  platform: `register_component` is the application-facing entry, takes
  backend-neutral `RenderOptions` and a neutral `scene::Scene`, builds the
  backend's device domain, wraps the scene in `NeutralScene` and hands a
  `WgpuRuntime<NeutralScene<S>>` to the platform's generic `register`;
  `register_wgpu` is the backend-typed escape hatch for a custom
  `WgpuScene`.
- **`nsh-render-core`** is the backend-neutral contract and the wire
  vocabulary. It depends only on `serde_json`; it does not depend on wgpu,
  NSH or a platform. Besides updates, input, frames, device options
  (`RenderOptions`, `AdapterPreference`) and the wire protocol, it owns the
  presenter seam (`Frame`, `SharedSurface`, `SharedFrame`, `TexturePool`,
  `AdapterLuid`, `SharedHandles`, `TARGET_SLOTS`) and the host seam
  (`Runtime`, `ViewHandle`, `FrameSink`, `EventSink`, `RenderEvent`).
- **`nsh-render-wgpu`** owns the wgpu device domain, the scene worker, the
  GPU-side target pool and texel readback. It implements the contract's
  seams: `WgpuRuntime<S>` is a `Runtime`, `WgpuHandle` is a `ViewHandle`
  and (on Windows) `SharedTexturePool` is a `TexturePool`; workers emit
  `nsh_render_core::Frame` directly. `NeutralScene<S>` implements
  `WgpuScene` for any backend-neutral `scene::Scene`; it drives
  `nsh-render-scene-wgpu::SceneRenderer` and drains the scene's
  `SceneEvents` queue through the worker's sink. The test-only parity check
  renders the same scene on wgpu and `nsh-render-cpu` and compares the
  pixels.
- **`nsh-render-scene-wgpu`** is the neutral draw vocabulary on wgpu:
  one pipeline per shading mode, a line pipeline, a depth buffer, a
  per-draw uniform slot, an on-demand `R32Uint` id target and the
  per-device-generation mesh cache. It takes raw wgpu handles and depends
  only on the contract and wgpu, so it builds on wasm32 and Windows and is
  shared by the native worker and the web presenter; it never depends on
  `nsh-render-wgpu` or a platform crate.
- **`nsh-render-cpu`** is the deterministic software backend. It
  implements the same host seam with one worker thread per view, consumes
  the backend-neutral `scene::Frame` draw list, rasterises it into
  premultiplied RGBA8 with a depth buffer, answers picks from a second
  rasterisation into a `u32` id buffer, and delivers
  `nsh_render_core::Frame::Readback`. It depends only on the contract and
  never on `nsh-render-wgpu`; it grants a sample count of 1 only and
  documents that there is no neutral capability negotiation yet.
- **`nsh-render-component`** owns the native-component host rules shared by
  the platform presenters: host props, capture environment variables,
  event forwarding, the frame gate, the JS pointer state machine and the
  pre-spawn queue. It takes `Frame` and `EventSink` from the contract,
  has no vendor, backend or platform dependency, so its logic is testable
  on any machine.
- **`nsh-render-macos` / `nsh-render-windows`** own the NSH component, the
  native view/window, the display side of the presenter, the platform clock
  and input mapping. Both are generic over `R: Runtime` and register any
  runtime; they depend on the contract only, never on a backend.
- **`nsh-render-web`** is the independent WebGPU offscreen presenter. It
  renders the neutral `scene::Scene` with the same `SceneRenderer` as the
  native backend through `WebRenderHost::render_scene`, then reads the
  offscreen target back as RGBA8 and encodes a PNG data URL.

The dependency direction is checked by `scripts/verify.sh`:
`nsh-render-core` depends only on `serde_json`; the backends, component and
platform crates depend on `nsh-render-core` and never on the facade;
`nsh-render-cpu` must not depend on `nsh-render-wgpu`;
`nsh-render-scene-wgpu` may depend only on `nsh-render-core` and `wgpu`,
never on `nsh-render-wgpu` or a platform crate; the component and
both platform crates must not depend on `nsh-render-wgpu`; and
`nsh-render-component` must not depend on NSH, a platform crate or an
Objective-C/Win32 binding. Only `nsh-render` depends on all of them: it is
the single place that knows a backend × platform pair.

## Module map

```text
crates/nsh-render/src/
  lib.rs              re-exports and the application prelude

crates/nsh-render-core/src/
  lib.rs              re-exports only
  update.rs           SceneUpdate, UpdateQueue (coalescing)
  input.rs            RenderInput, PointerInput, Key, Modifiers, ButtonMask
  frame.rs            PhysicalSize, RenderFrame, FrameGate
  presenter.rs        Frame, SharedSurface, SharedFrame, TexturePool,
                      AdapterLuid, SharedHandles, TARGET_SLOTS
  host.rs             Runtime, ViewHandle, FrameSink, EventSink, RenderEvent
  options.rs          RenderOptions, AdapterPreference
  scene.rs            Scene, View, Frame (draw list), Mesh, Material,
                      Shading, Lines, Light, Draw, DrawId, Pick, PickResult
  presentation.rs     PresentMode (wire values unchanged)
  stats.rs            RenderStats
  readback.rs         ReadbackRequest/Result, MAX_READBACK_BYTES
  error.rs            RenderError
  protocol.rs         events/props/codes, stats_json, error_json

crates/nsh-render-cpu/src/
  lib.rs              crate documentation and exports
  runtime.rs          CpuRuntime/CpuHandle: Runtime and ViewHandle, worker,
                      pick answers
  raster.rs           the software rasteriser (meshes, shading, lines, ids)

crates/nsh-render-scene-wgpu/src/
  lib.rs              SceneRenderer: pipelines, depth, per-draw uniforms,
                      on-demand id target, per-generation mesh cache; raw
                      wgpu handles only
  neutral.wgsl        one vertex path per primitive, shading and id entries

crates/nsh-render-wgpu/src/
  lib.rs              public backend contract (handle, scene traits) and spawn
  runtime.rs          WgpuRuntime: Runtime and ViewHandle implementations
  control.rs          ViewportControl: the one visible/continuous/rate/size/scale state
  clock.rs            DomainClock: vsync de-duplication, fan-out, rate aggregate
  device/             domain, adapter, context, options, cache, loss
  capabilities.rs     target capability preference/grant/negotiation
  neutral.rs          NeutralScene: scene::Scene + SceneEvents as a WgpuScene
  present/            TargetPool, TargetSlot, TargetBacking, PresenterFacts,
                      PoolPlan/PoolDecision, readback/iosurface/shared_texture
  texel_readback.rs   one generation's staging buffers and pending readbacks
  event.rs            typed host-event payloads and their one wire()
  worker/             mod (loop), message, schedule, recovery, pacing,
                      generation, render, tests/

crates/nsh-render-component/src/
  control.rs          HostProp::parse (paused, frameRate)
  capture.rs          CaptureRequest (NSH_RENDER_CAPTURE/_AFTER)
  events.rs           forward_event (Business/Error/Stats)
  frame.rs            gated_frame_sink (liveness + FrameGate)
  pointer.rs          PointerAdapter (JS pointer command -> PointerInput)
  pending.rs          PreSpawnQueue (bounded pre-spawn messages)

crates/nsh-render-macos/src/    lib.rs, host.rs, view.rs, presenter.rs, capture.rs, input.rs, clock.rs
crates/nsh-render-windows/src/  lib.rs, host.rs, presenter/{mod,shared,readback}.rs,
                                composed.rs, clock.rs, capture.rs
crates/nsh-render-web/src/      lib.rs (WebGPU offscreen presenter: start_frame,
                                render_scene, readback, png_data_url)
```

## Native host seam

A platform crate never names a backend type. It drives a
`nsh_render_core::Runtime`: `spawn` creates one `ViewHandle` per view,
`tick` drives the runtime's shared clock and the frame/event sinks carry
`nsh_render_core::Frame` and `RenderEvent`. The scene type is opaque to the
platform, so `register<R: Runtime>` and the host structs are generic.

`nsh-render-wgpu` implements the seam: `WgpuRuntime<S>` is the `Runtime`,
`WgpuHandle` the `ViewHandle` and `SharedTexturePool` (Windows) the
`TexturePool` the presenter handshakes with. `Frame` has one variant per
presentation path: CPU pixels (`Readback`), an opaque Apple `SharedSurface`
valid for the present call, or a Windows `SharedFrame` carrying the pool,
slot and produced-fence value.

The Objective-C view class cannot be generic (`define_class!` does not
support generic types), so `NativeRenderView` holds a type-erased
`ErasedViewHandle` and an erased `ClockControl`; `MacHost<R>` and
`Clock<R>` themselves are generic over `R`.

## Scene vocabulary

An application scene implements `nsh_render_core::scene::Scene`: `update`
receives the same ordered updates the runtime delivers, and `frame`
describes one frame as a draw list — a clear colour, a camera, one
directional light, meshes with a flat or lambert material, and line
segments. Math crosses as plain `[[f32; 4]; 4]` and `[f32; 3]` arrays, so
the module names no rendering API, no GPU object and no platform.

Two implementations prove the seam. `nsh-render-scene-wgpu` records the
list on wgpu — one pipeline per shading mode, a line pipeline, a depth
buffer, a per-draw uniform slot and a per-generation mesh cache — and
builds on native and wasm alike; `nsh-render-cpu` rasterises it on the CPU
into `Frame::Readback`. Both agree on the semantics the vocabulary
promises: premultiplied output, a depth-tested mesh pass, lines after
meshes, no back-face culling. `nsh_render_wgpu::NeutralScene` adapts any
`Scene` to the wgpu worker, and the facade's `register_component` wraps an
application scene in it; a scene with business events (a click selects a
draw) implements `SceneEvents` next to `Scene`.

### Picking

A scene draws, and asks the frame which draw is under a position.
`Frame::draw` returns the mesh's `DrawId` — dense from 0 in draw order and
valid for that frame only; `draw_lines` returns none because line segments
are not pickable. `Frame::pick(request_id, position)` records a pick in
logical points of the view, and the runtime answers it exactly once by
calling `Scene::picked(PickResult)` on the render worker. The scene is the
consumer of a pick, so there is deliberately no `RenderEvent` variant: a
JS-facing event would change the host wire protocol, and a scene that wants
to tell its application about a selection queues a business event as it
always has.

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
pick. `nsh-render-scene-wgpu` renders an `R32Uint` id target, created on
demand, depth-tested against the colour pass's depth buffer with `Equal`
and no depth writes, so exactly the surface the colour pass kept writes an
id; `nsh-render-wgpu` copies the one texel each pick needs through the
existing `TexelReadbackService` (`WgpuTarget::readback`) and delivers the
result from the worker's per-turn device poll. The id target requests
`COPY_SRC` because it is read back. An IOSurface target and a shared
texture (the destination the host shows) do not request it, because
nothing copies them; the CPU-readback presenter's targets do, because the
presenter copies every frame, and so does the private render texture of a
copy-mode shared frame, which is copied into the shared texture in the
frame's own submission. `copy_source` stays a truthful capability
statement: the platform can copy, and each pool asks for the usage it
actually needs.

Deliberately absent: custom shaders, textures, MSAA, blending and several
passes per frame. These are rendering features, not seam concerns: roadmap
items 8-10 own the ones already planned (capability negotiation, hover
pick/box select and the input model), and custom shaders stay the escape
hatch's job. An application that needs them today writes a `WgpuScene` and
registers it with `register_wgpu`.

## GPU lifetime and ownership

A worker distinguishes four lifetimes:

1. **The scene** owns CPU application state and survives restarts.
2. **The device generation** is a domain-wide counter bumped on every device
   creation. `WgpuContext::generation` names it.
3. **`DeviceGeneration`** owns everything derived from one generation: the
   `TargetPool`, the `TexelReadbackService` and the `WgpuContext`, plus the
   completion channel. Its fields are declared in that order, and Rust drops
   fields in declaration order — so the Windows adopted D3D12 textures and
   the readback staging buffers die before the device they belong to. Do not
   reorder those fields.
4. **The target pool** holds `TARGET_SLOTS` slots built for one `PoolPlan`
   (readback, IOSurface or shared texture). A slot is picked only when it is
   not in flight and the presenter released it: a readback slot is free once
   its completion was collected, an Apple surface once it is neither the last
   shown slot nor `IOSurfaceIsInUse`, a Windows shared slot once the host's
   consumed fence passed it.

A restart reports the cause as an `error`, drops the `DeviceGeneration`
(which drops buffers, fences and textures and closes the completion channel,
so late callbacks go nowhere), backs off, acquires the domain's device,
calls the scene's `teardown`/`setup` and reports `deviceReady` (first
generation) or `deviceRecovered`.

## Control plane and data plane

`ViewportControl` is the single shared state for visibility, continuous
mode, the frame-rate cap, the target size and the scale factor. The handle
writes it; the worker and the domain clock read it. These changes are never
messages and cannot be lost to a full update channel.

The bounded update channel carries ordered business updates (`Update`),
ticks (`Tick`, droppable — the worker folds them into one frame and the
domain counts full-channel tick drops) and resets (`Reset`, sent with a
blocking send so it is neither lost nor reordered). Shutdown is an atomic
flag plus a best-effort wake: the flag is the truth.

## Wire protocol

The native-component protocol is a live contract with the app's TSX code;
`nsh-render-core/src/protocol.rs` is its single owner.

Events: `deviceReady`, `deviceRecovered`, `targetChanged`,
`overloadRecovered`, `frameStats`, `error`.
Props interpreted by the host: `paused`, `frameRate`. Every other prop,
command and input is forwarded to the scene unchanged.

Error codes: `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`,
`ERR_NSH_RENDER_INVALID_OPERATION`, `ERR_NSH_QUOTA_EXCEEDED`,
`ERR_NSH_RENDER_DEVICE_LOST`, `ERR_NSH_RENDER_RECOVERY_EXHAUSTED`,
`ERR_NSH_RENDER_READBACK_{TOO_LARGE,OUT_OF_BOUNDS,UNSUPPORTED_FORMAT}`,
`ERR_NSH_RENDER_FORCED_FAILURE`.

`frameStats` keys: `submitted`, `displayed`, `coalesced`, `ticks`,
`rendered`, `skippedInvisible`, `skippedCapped`, `skippedBusy`,
`tickTimestamp`, `tickInterval`, `effectiveRate`, `presentMode`,
`generation`, `targetWidth`, `targetHeight`, `targetBytes`, `poolSlots`,
`poolInFlight`, `readbackBytes`, `updateMs`, `updateMsMax`, `encodeMs`,
`encodeMsMax`, `presentMs`, `presentMsMax`, `slotCycleMs`,
`slotCycleMsMax`. `presentMode` is `iosurface`, `sharedTexture`, `dmaBuf`
or `readback`.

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
  diagnostic window — the same window the `pacing` log line describes.

## Platform differences

- **macOS**: each visible view arms its own `NSView.displayLink`; the domain
  de-duplicates the callbacks of one vsync and fans one tick out to visible
  workers. Hiding a view (hidden, minimized, occluded, off screen, zero
  sized) stops its link and reports the viewport invisible.
- **Windows**: the host gives a component no visibility callback. One clock
  thread per device domain paces on `DwmFlush` and ticks while any viewport
  of the domain painted within the last 500 ms. Visibility is therefore a
  **domain-wide paint gate**, not per-view: a covered viewport of a painting
  domain can still receive ticks. Per-view visibility needs a host callback
  and is future work.
- **Windows**: the wgpu backend's default is `wgpu::Backends::DX12`. The
  composition presenter opens shared textures through its D3D11/D2D device,
  and only a D3D12 texture can be shared with it, so the default never falls
  back to Vulkan. `WgpuOptions::backends` is the documented escape hatch;
  applications that never name `WgpuOptions` get the policy through
  `register_component` and `RenderOptions`.
- Windows frames reach the screen through a shared D3D12 texture copied into
  a window-owned snapshot, or through CPU readback when the shared path is
  unavailable; a capture run selects readback because a shared frame has no
  pixels to dump.

## Verification matrix

Run `scripts/verify.sh` for the full local matrix (format, clippy with
`-D warnings`, workspace tests, docs, the demo host, the facade feature
matrix, Windows and wasm cross-checks, the demo wasm check and the
dependency-direction check, which also enforces that no platform or
component crate depends on `nsh-render-wgpu` and that the software backend
does not either). Every step logs under `target/verify/` and any failure
exits non-zero.
`scripts/verify.sh --quick` runs the host-only subset.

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

The web presenter is verified with `nsh run --target web` (wasm target,
`llvm-ar`, `wasm-bindgen-cli`; see the README).

## Review checklist

- GPU pass resources belong to the scene (a `WgpuScene`) or to the neutral
  renderer; the final target belongs to `nsh-render-wgpu`'s present module;
  display-side resources belong to the platform host.
- Protocol strings live only in `nsh-render-core/src/protocol.rs` or
  `nsh-render-component`; other crates use the constants.
- Platform and component crates speak the contract only: a backend type
  (`WgpuDeviceDomain`, `WgpuHandle`, `SharedTexturePool`) must not appear
  there. The facade is the one place that pairs them.
- `nsh-render-core/src/scene.rs` describes what to draw, never how: it must
  not mention wgpu, a platform, a GPU, pipelines, buffers or passes, and
  math crosses the seam as plain `[[f32; 4]; 4]` / `[f32; 3]` arrays.
  Clipping, rasterisation and shading belong to `nsh-render-scene-wgpu` and
  `nsh-render-cpu`. The two backends must agree on the semantics the
  vocabulary promises: premultiplied output, depth-tested meshes, lines
  after meshes, no back-face culling, and a pick answered exactly once
  (or dropped when the generation changed) from a `DrawId` of the frame
  that owed it. An id pass belongs to a frame that owes a pick and to no
  other.
- The control plane is lossless; the update plane is bounded and may drop
  (with the overload episode reported once).
- `DeviceGeneration` owns the pool, the texel readback service and the
  context, in that field order.
- Tests for a module live in `<module>/tests.rs` (or `worker/tests/` with
  shared support); a new pure rule gets a truth-table test.
- Every change runs `scripts/verify.sh`; a Windows-only change needs a
  Windows machine run, not just the cross-check.
