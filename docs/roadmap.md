# Roadmap

Rendering a business scene with wgpu as an NSH native component and hosting
external renderers through a zero-copy bridge are both proven on macOS,
Windows and the web. What separates the current foundation from a long-lived
rendering host is two complementary tracks: closing the gaps in the built-in
DCC foundation in the short term, and expanding the bring-your-own-renderer
(BYOR) zero-copy host contract in the long term. This document records that
engineering plan.

Each item names its goal, what exists today and what remains, with a status
verified against the code: **done**, **partial**, **not started** or
**deferred (upstream)**.

## Strategic direction

1. **Long-term north star — BYOR zero-copy host.** The six-stack integration
   benchmark (`docs/design/render-integration-benchmark-results.md`) clarified
   where `nsh-render` actually differentiates: compositing frames from a
   *foreign* device or process directly as a native OS layer with zero copies
   (`0.06 ms` median handoff on macOS, zero frames rendered while occluded,
   unified focus, system rounded-corner clipping and opacity). Long-term
   investment prioritizes this bridge: Stage 2 host-owned render targets
   (`docs/design/target-handoff.md`), Linux DMA-BUF presentation, mobile
   presenters, foreign-engine integration patterns and a frozen `1.0` contract.
2. **Short-term priority — close the built-in DCC foundation gaps.** The same
   benchmark exposed the current weaknesses of the built-in stack: the starter
   scene vocabulary costs `8–20 µs` per draw (cloning and content-hashing
   meshes per draw vs `~150 ns` in direct wgpu stacks), driven pacing caps the
   60 Hz load ceiling, and several P1/P2 capabilities were partial (target
   capability implementations, picking, input, reliability holes on Windows
   composed mode and web, DX and automated stress tests). Phase 1 closed
   these gaps so the built-in path is fast, reliable and immediately usable.
3. **Upstream `vendor/nsh` boundary.** Upstream coordination with
   `longbridge/nsh` is now complete for the Windows and web gaps (synced via
   `vendor/nsh` `4c813521c`):
   - **Web zero-copy (Route C):** landed via NSH 0.9+ `player.registerComponent`
     plus Stage 2 `ViewBinding::targets` (`docs/design/web-canvas.md`).
   - **Windows cross-check & composed visibility (`longbridge/nsh#7853`, `#7854`):**
     landed upstream; `Surface::release_surface` and `app_window::release_surface`
     deliver `placed(None)` on window hide/minimize, and `WindowsHost::placed`
     forwards per-view `set_visible(false)` / `set_visible(true)` and clears
     cached placement state in `ComposedPresenter::hide`.
   - **Windows per-window DPI (`longbridge/nsh#7852`):** upstream documented
     the reactive window-scale prop route (`currentWindow().state()?.scaleFactor
     ?? pixelRatio()`); `ts/render-component.ts` injects it automatically on
     Windows as `displayScale` (`nsh_render_windows::DISPLAY_SCALE_PROP`),
     which `WindowsHost` stores and redraws on change (keeping `window_scale()`
     only as a fallback for bare Rust hosts that omit the prop).

   See [docs/design/upstream-nsh-windows.md](design/upstream-nsh-windows.md)
   for the historical specification and final resolution record.

## Phased plan

- **Phase 1 — Short term (v0.2): Built-in DCC foundation & benchmark-driven
  hardening (no upstream NSH changes) — landed.**
  - Fix built-in `Scene` per-draw throughput and driven presenter pacing
    (item 15).
  - Make macOS main-queue presentation non-blocking/coalescing (item 2) and add
    pause-when-clean clocking (item 4).
  - Close reliability and parity holes: Windows composed-mode device-loss
    recovery (item 6), web `register_scene` parity (item 11) and web
    `device.lost` recovery (item 3).
  - Land real P1 DCC capabilities inside `nsh-render`: MSAA, HDR, alpha
    composition and `renderScale` (item 8); hover pick, box select, auxiliary
    buffers and web picking (item 9); complete input model (item 10).
  - Close P2 DX and verification gaps: public capture and reset/recovery APIs,
    generated TypeScript declarations (item 11); revisioned resource cache,
    async upload, eviction and memory budget (item 12); GPU timestamp queries
    and percentile profiling (item 13); multi-viewport, resize/device-loss
    storm, soak and performance regression CI (item 14).
- **Phase 2 — Medium term (v0.3): BYOR Stage 2 architecture & desktop
  completeness.**
  - Stage 2 host-owned render targets (`docs/design/target-handoff.md`,
    item 16) have landed additively via `ViewBinding::targets` on macOS and
    iOS (`AppleTargetPool` + `IOSurface` + CPU `IOSurfaceLock`), Windows
    (`WindowsTargetPool`: D3D11↔D3D12 shared textures and fences for GPU
    sources, pre-allocated RGBA8 `CpuPixels` + `UpdateSubresource` for CPU
    sources), Linux (`LinuxTargetPool`: host-owned RGBA8 `CpuPixels` slots and
    `TargetHandle::DmaBuf` slots allocated through dynamically loaded
    `libgbm.so.1` on a DRM render node or via linear `/dev/udmabuf`, with
    `TargetSync::Ready`/`TargetSync::SyncFd` completion), the CPU backend
    (direct `TargetHandle::CpuPixels` write) and the web (`WebTargetPool`:
    `TargetHandle::WebCanvas` over the page's `nsh-render.surface` canvas,
    shared `GPUDevice` + 4× MSAA resolve, and a `Cpu2d` backing with
    `putImageData`), with the `HostTargets` adapter (per-slot import cache,
    MSAA resolve, Linux DMA-BUF import) and the
    `minimal-source`/`vello-source`/`vulkan-source` BYOR examples consuming
    them. The Windows shared-texture and CPU backings, and the Vulkan
    example's Stage 2 import on macOS and Windows, have run on real Windows
    hardware (RTX 5070 + AMD Radeon, multi-GPU) with a live `dcc-demo`
    capture. Linux Stage 2 CPU and DMA-BUF targets and `vulkan-source`'s Linux
    Stage 2 import are covered under headless Xvfb + lavapipe CI.
  - Build the Linux presenter (`crates/nsh-render-linux`, item 7): the
    portable GTK presenter, `Frame::DmaBuf` contract with GTK import, pen/touch
    input, Stage 2 `CpuPixels` and DMA-BUF pools, wgpu Vulkan DMA-BUF producer
    (display-advertised modifiers with linear fallback), explicit sync-fd
    handoff and `vulkan-source`'s Linux DMA-BUF export and Stage 2 import are
    all **landed**. Real Linux hardware validation on AMD/Intel/NVIDIA GPUs
    under Wayland and X11 compositors remains the final hardware-only check
    beyond headless Xvfb + lavapipe CI. Windows per-view visibility and
    per-window DPI wait on upstream `longbridge/nsh`; the copy-ready patch
    specification is
    [docs/design/upstream-nsh-windows.md](design/upstream-nsh-windows.md).
- **Phase 3 — Post-public: Upstream-coupled improvements — landed.**
  - Web zero-copy Route C **landed** via NSH 0.9+ (`nsh.json` `web.host` →
    `player.registerComponent("nsh-render.surface")` + Stage 2
    `TargetHandle::WebCanvas`; see `docs/design/web-canvas.md`).
  - Windows upstream fixes **landed** (`longbridge/nsh#7853` cross-check guard,
    `#7854` composed `placed(None)` on window hide/minimize, `#7852` documented
    `currentWindow().state()?.scaleFactor ?? pixelRatio()` prop contract wired
    through `ts/render-component.ts` and `nsh-render-windows`).
- **Phase 4 — Long term (v1.0): Mobile hosts, BYOR ecosystem & contract
  freeze.**
  - Mobile presenters (item 17): the iOS presenter **landed** (shared Apple
    IOSurface core via `nsh-render-apple`, UIKit view, `CADisplayLink` clock
    with background pause, touch/Pencil/gesture/keyboard input); Android
    (`AHardwareBuffer` / `SurfaceControl`) remains.
  - BYOR multi-engine integration ecosystem (C/C++ Vulkan/Metal/DX12 via FFI,
    Vello GPU, Bevy/custom engines; item 16).
  - Remove legacy source-owned pool compatibility paths once Stage 2 migration
    completes, freeze the `nsh-render-core` contract and wire protocol, and
    cut `1.0`.

## Status at a glance

| # | Area | Priority | Status | Phase |
| --- | --- | --- | --- | --- |
| 1 | Shared device domain per surface | P0 | **done** | P0 |
| 2 | Zero-copy macOS presenter (IOSurface + coalescing mailbox) | P0 | **done** | P0 / Phase 1 |
| 3 | Lifecycle recovery (native, Windows composed, web `device.lost`) | P0 | **done** | P0 / Phase 1 |
| 4 | Native frame clock & pause-when-clean visibility scheduling | P0 | **done** (Windows composed `placed(None)` landed via `longbridge/nsh#7854`) | P0 / Phase 1 / Phase 3 |
| 5 | Backpressure and overload recovery | P0 | **done** | P0 |
| 6 | Windows presenter (D3D12 shared texture + DirectComposition) | P1 | **done** (per-window `displayScale` prop landed via `longbridge/nsh#7852`) | P1 / Phase 1 / Phase 3 |
| 6b | Zero-copy frame contract (`Frame::Surface` / `Frame::Shared`) | P1 | **done** (web Route C **landed** via Stage 2 `TargetHandle::WebCanvas`) | P1 / Phase 2 / Phase 3 |
| 7 | Linux presenter and capability negotiation (`Frame::DmaBuf`) | P1 | **partial** (GTK presenter, DMA-BUF import, wgpu producer/modifiers, explicit sync-fd, Stage 2 DMA-BUF, `vulkan-source` Linux export/import, pen/touch and stress tests landed; real Linux GPU/Wayland/X11 compositor validation remains the final hardware-only check) | Phase 2 |
| 8 | Render target capability protocol (MSAA, HDR, alpha, `renderScale`) | P1 | **done** (Stage 2 convergence in Phase 2) | Phase 1 / Phase 2 |
| 9 | Picking and asynchronous queries (point/hover/box/aux + web) | P1 | **done** | Phase 1 |
| 10 | Complete input model (pointer/chords/touch/IME/keymap) | P1 | **done** | Phase 1 |
| 11 | Registration, TS declaration sync, public capture & reset/recover | P2 | **done** | Phase 1 |
| 12 | Revisioned resource cache, memory budget, async upload & hot reload | P2 | **done** | Phase 1 |
| 13 | Statistics, GPU timestamps, percentiles & diagnostics | P2 | **done** | Phase 1 |
| 14 | Automated verification (stress, soak, throughput regression) | P2 | **partial** (Linux DMA-BUF stress/soak landed; multi-config perf baselines open) | Phase 1+ |
| 15 | Built-in scene throughput and driven pacing | P2 | **done** | Phase 1 |
| 16 | Host-owned render targets (Stage 2) & BYOR ecosystem | P3 | **partial** (macOS + iOS Apple targets + Windows shared/CPU + Linux CPU/DMA-BUF + web Route C landed, CPU/DMA-BUF on headless Linux CI and Windows on real hardware; `vulkan-source` Stage 2 on the desktop hosts; Windows per-view visibility / per-window DPI ([upstream spec](design/upstream-nsh-windows.md)), real Linux GPU/compositor validation, Android & Stage 1 removal/1.0 freeze remain) | Phase 2 / Phase 3 / Phase 4 |
| 17 | Mobile presenters (iOS and Android) | P3 | **partial** (iOS presenter landed: shared `nsh-render-apple` core, Stage 2 `IOSurface` targets, `CADisplayLink` clock with background pause, UIKit touch/Pencil/gesture/keyboard input (cross-checked on sim/device; real sim/device run remains); Android remains) | Phase 4 |

## Target structure

One NSH surface owns one render device domain; every viewport of that
surface lives under it. There are no global singletons: a second surface
gets a second domain, and a domain whose scenes disagree on required
features or limits refuses or groups them explicitly.

```text
NSH surface (AppView)
└── render device domain — one adapter / device / queue per surface
    ├── worker pool — scene workers; the UI thread never touches the GPU
    ├── GPU resource cache — shared pipelines, textures and mesh buffers,
    │   keyed by device generation, resource id and content revision
    ├── memory budget — quotas and eviction across viewports
    └── viewports — independent resize, pause and destruction
        ├── viewport A → scene worker → target pool → platform presenter
        ├── viewport B → scene worker → target pool → platform presenter
        └── viewport C → …
```

## P0 — From demo to a reliable render component

### 1. Shared device domain per surface, not one device per viewport — done

**Goal.** One adapter, device and queue per surface; shared pipelines,
textures and mesh caches; viewports with independent resize, pause and
destruction; explicit refusal or grouping when feature or limit
requirements differ; no global singletons.

**Today.** `WgpuDeviceDomain` in `crates/nsh-render-wgpu/src/device/domain.rs`
holds one shared `Device`/`Queue`, initializes lazily on the first scene
worker (the UI thread never blocks on device creation) and offers a
type-checked resource cache through `WgpuContext::shared_resource`. The
demo creates one domain per AppView whose two viewports share its
Device/Queue (`examples/dcc-demo/native/src/lib.rs`), while each viewport's
`NeutralScene` owns its own pipelines and mesh cache and still resizes,
pauses and shuts down on its own worker.

**Remaining.** Per-scene feature and limit negotiation — a domain takes one
`WgpuOptions` today and has no way to refuse or group scenes whose
requirements differ. The domain-wide revisioned resource cache and its
optional memory budget have landed (item 12).
The module boundaries, the wire protocol and the statistics semantics are
now single-source (see `docs/architecture.md`); keep new protocol names in
`nsh-render-core/src/protocol.rs` and new host rules in `nsh-render-component`.

### 2. A truly zero-copy macOS presenter — done

**Goal.** wgpu/Metal renders into IOSurfaces shown as `CALayer.contents`;
three frame slots; `IOSurfaceIsInUse` checks; the displayed texture is
never redrawn; old pools drain on resize; frames coalesce instead of
waiting for the UI; consistent sRGB and color space; readback kept as the
compatibility fallback.

**Today.** `crates/nsh-render-wgpu/src/present/iosurface.rs` allocates a
configurable pool (default 3, range 2..=8 via `WgpuOptions::with_slots`) of
sRGB-tagged IOSurfaces and wraps each in a Metal texture. The worker in
`crates/nsh-render-wgpu/src/worker/render.rs` reuses a slot only when it is not in
flight, not on screen and `is_in_use` is false; on resize it recreates the
pool only once the old one has drained. Since item 6b, native builds never
silently fall back to CPU readback — a device that cannot export an IOSurface
reports `FEATURE_UNAVAILABLE` (readback exists only on web or under the
test-only `readback-frames` feature). `crates/nsh-render-macos/src/presenter.rs`
sets the surface as the layer's contents and drops stale frames by serial, so
the IOSurface path performs no per-frame CPU readback or pixel copy (`0.06 ms`
median handoff for an external Vulkan IOSurface in the benchmark).

**Remaining.** None in the Phase 1 scope. The main-queue hand-off is now a
coalescing mailbox (`crates/nsh-render-apple/src/mailbox.rs`): the worker
posts the newest delivery and returns, a superseded delivery drops and
releases its slot at once, the IOSurface is retained before the sink
returns, and the component drains the mailbox on teardown. A visible but
clean viewport pauses its display link (item 4).

### 3. Lifecycle recovery for device and presentation — done

**Goal.** Distinguish scene lifetime, device generation, presentation
generation and target-pool generation; survive device loss, adapter change,
a window moving across displays, DPI changes, a native view reparented into
another window, backgrounding and return, a presenter that fails to be
created, readback failures and errors returned by `setup`/`update`/`render`.
On recovery keep the CPU scene/document, stop the old generation, call
`teardown`, create the new device and context asynchronously, call `setup`,
rebuild pipelines, textures, depth and the target pool, then restore the
last valid frame — and never let a frame from an old generation appear on a
new one.

**Today.** The domain bumps a monotonic `AtomicU64` generation on every
device creation and hands it out through `WgpuContext::generation`
(`crates/nsh-render-wgpu/src/device/domain.rs`); the shared resource cache is
tagged with the creating generation, so `setup` rebuilds pipelines, buffers
and bindings on the new device. The worker (`Worker` in
`crates/nsh-render-wgpu/src/worker/recovery.rs`) keeps the scene object across restarts
and recovers from a lost device, a domain device replaced by another scene,
a failed frame completion or a failing `setup`/`render` the same way:
report the cause as an `error` event, `teardown`, exponential backoff
(`WgpuOptions::recovery`), acquire the domain's device — creating the next
generation when its own is still current — `setup`, rebuild the target pool
(re-probing platform capabilities for the new device), then redraw.
Attempts are bounded; a generation that dies before `stable_for` counts
against the same budget, and exhaustion is one terminal
`ERR_NSH_RENDER_RECOVERY_EXHAUSTED` error before the worker stops. Device
loss is detected without blocking: the domain's `set_device_lost_callback`
records a per-generation notice the workers pick up from `Device::poll`.
Every successful (re)`setup` emits `deviceReady` with the generation, and a
restart that succeeds emits `deviceRecovered` with the generation, attempts
and cause. Completions travel on per-generation channels and the macOS
presenter drops any frame from a superseded generation (`FrameGate` in
`crates/nsh-render-core/src/frame.rs`), so a stale frame can never be presented;
the last valid frame stays on screen because the layer retains it.
`NSH_RENDER_FORCE_DEVICE_LOST=<serial>` and
`NSH_RENDER_FORCE_SETUP_FAILURE=<n>` force a loss or a failing setup for a
real run. Window moves, DPI changes and reparenting still only rebuild the
target pool at the new size — no restart.

Every presenter now rebuilds a lost device. The native wgpu workers restart
under their bounded policy; the web runtime handles the `device.lost`
promise the same way (re-request with an exponential backoff, bump the
generation, mark every view dirty, emit `deviceRecovered`, or
`ERR_NSH_RENDER_RECOVERY_EXHAUSTED` when the budget is spent); and the
Windows composed presenter rebuilds its own D3D11/D2D device and swap chain
after `DXGI_ERROR_DEVICE_REMOVED`, `DXGI_ERROR_DEVICE_RESET` or
`D2DERR_RECREATE_TARGET`, within its own bounded retry budget. Nothing
re-uploads a restored frame into the new generation; presentation relies on
the layer keeping the last one.

### 4. A native frame clock and visibility scheduling — done

**Goal.** A display link drives presentation; invisible, minimized,
occluded or zero-sized views do not render; on-demand by default with
continuous as an option; a frame-rate cap; several viewports sharing one
clock; pointer-driven interaction answered within the frame being shown.

**Today.** On Windows a component brings its own clock: NSH's Windows
host has no display link a component can arm, so `crates/nsh-render-windows`
runs one clock thread per device domain that paces on the compositor
(`DwmFlush`, or a frame at 60 Hz without one) and calls
`WgpuDeviceDomain::tick` only while a viewport of the domain paints — the
last `draw` is the visibility proxy, since the host gives a component no
per-view visibility callback. Windows visibility is therefore a domain-wide
paint gate, not per-view. On macOS each visible native
view arms one `NSView.displayLink`
(macOS 14+) in `crates/nsh-render-macos/src/clock.rs`, and the device
domain is the single logical clock: `WgpuDeviceDomain::tick`
(`crates/nsh-render-wgpu/src/device/domain.rs`, platform-neutral) de-duplicates
the callbacks of one vsync — every view on a display fires its own link —
and fans one `Tick` (one timestamp, one interval) out to every visible
worker. The worker (`crates/nsh-render-wgpu/src/worker/mod.rs`) blocks on its
channel between ticks instead of polling: on-demand (the default) renders
at most one frame per tick and only when dirty, continuous mode renders
every tick, and a tick is skipped and counted while the viewport is
invisible or zero-sized (`skipped_invisible`), ahead of its frame-rate cap
(`skipped_capped`) or finding every frame slot still held by the display
side (`skipped_busy`). A busy tick owes its frame: the render stays
pending and is retried on the 1 ms fallback completion poll (with direct
wakes from the GPU completion callback), so a slot freed
mid-vsync is picked up within the same tick interval and only a newer
tick supersedes it. (Measured: under a compositor that holds an
IOSurface for two to three vsyncs after present, retrying only on the
next tick loses a third of the rate; the completion-poll retry does not,
at the same three slots.) Once a second each active worker logs a
`pacing` line at `info` level with the counters' deltas, the busy-slot
breakdown and the per-phase timings from tick to reusable slot. A dirty worker whose clock stalls — no tick for about
50 ms — renders anyway and logs the stall once, so a display link that
never fires cannot wedge the viewport. A pointer update marks the worker
dirty and the following tick draws it: input lands on screen within one
vsync.

Visibility follows AppKit's own conditions for firing a view's link, read
ahead of it — the window ordered in, the app not hidden, the window not
minimized, some of it on a screen and not occluded (NSH's `Sight`), plus
the view not hidden and not zero-sized: an invisible viewport's link is
invalidated and the domain sends it no ticks, so it costs no wakeups, no
rendering and no GPU work, and the first tick after it shows renders. The
frame-rate cap is two-level: `WgpuOptions::frame_rate` is the domain-level
fallback and the per-viewport `frameRate` prop overrides it; the domain
asks the platform for the highest rate among its visible viewports and
each worker also skips a tick sooner than its own cap. A lost or replaced
device reaches even a hidden worker through `Wake`, so item 3 keeps
working while hidden. A visible but clean viewport pauses its display link
and resumes on any wake — an update, a resize, a scale change, a reset, a
readback completion or a new generation — so an idle viewport costs no
wakeups. `frameStats` carries the tick/frame counters, the
tick interval and the measured rate; the demo's status line shows it.
`NSH_RENDER_FORCE_HIDDEN=<ticks>[,destroy]` makes a viewport report itself
hidden every `<ticks>` ticks (and destroys the device at the first hide)
so a real run can show rendering stop, recovery while hidden and resume.

**Remaining.** Windows per-view visibility (replacing the domain-wide paint
gate) is **deferred (upstream)** until `vendor/nsh` exposes a per-view
visibility callback. The web runtime keeps its own
`requestAnimationFrame` loop. Pause-when-clean clocking has landed: a clean
viewport's link pauses and a wake listener resumes it.

### 5. Backpressure and overload recovery — done

**Goal.** State which props may be coalesced and which commands must never
be; how pointer moves coalesce; what a view does when its queue is full;
keeping the last valid frame; resynchronising props; a reset path; and no
repeated overload errors. A slow GPU should lose intermediate frames; real
overload should be one clear, recoverable error that neither blocks the UI
nor silently corrupts scene state.

**Today.** The coalescing policy is declared on `SceneUpdate`
(`crates/nsh-render-core/src/update.rs`): props and animated values are *state* —
two adjacent writes of one name coalesce into the latest, a `None` removal
winning as the latest write — while commands and input are *events* that
keep their order, never coalesce and act as barriers between the updates
around them; adjacent pointer moves of one pointer keep coalescing
losslessly (the latest position wins, the distance travelled accumulates).
`UpdateQueue` applies the contract by comparing each new update with the
last queued one only, so coalescing never grows the queue and a full queue
still reports `ERR_NSH_QUOTA_EXCEEDED` instead of silently dropping. A
burst of overflow errors collapses into one recoverable episode: an
`OverloadLatch` shared by the handle and the worker
(`crates/nsh-render-wgpu/src/worker/mod.rs`) counts drops from both overflow
points — the bounded worker channel and the bounded update queue — as one
pipeline, reports the episode's first drop as one
`ERR_NSH_QUOTA_EXCEEDED` whose message says further drops are counted, the
last valid frame stays on screen and the application should resend its
state or reset, and reports the first successful delivery after the burst
as one `overloadRecovered` event carrying the dropped count; drops in
between are silent. The reset path is `WgpuHandle::reset`: the worker
clears its pending updates (`UpdateQueue::clear`), forgets the overload
episode and calls the scene's `WgpuScene::reset` so it can forget derived
CPU state — without rebuilding GPU resources, which remains
`teardown`/`setup`'s job on device recovery — and the application resends
its props next, which is also the resynchronisation story after an
overload. A slow GPU or a slow display side still loses intermediate
frames — a busy tick defers and is superseded by a newer one
(`stats.skipped_busy`, `stats.coalesced`) — while the last displayed frame
stays on screen. The demo logs `overloadRecovered`.

**Remaining.** The automatic resend policy after an overload is the
application's own (the demo deliberately only logs the event). Other
GPU-side overload signals — a submit that blocks for a long time, say —
are not yet folded into the episode.

## P1 — General DCC capability

### 6. Windows presenter — done

**Goal.** wgpu/D3D12 into a shared D3D12 texture consumed by
D3D11/Direct2D/DirectComposition: NT handles, adapter agreement between
D3D12 and D3D11, shared fences, three buffers, reuse only after the display
side has consumed a frame, placement/clip/opacity, device loss and a
readback fallback.

**Today.** `crates/nsh-render-windows` registers a scene through the same
`register_scene` contract as macOS, and any BYOR source through
`register_renderer`. Native builds enforce the zero-copy contract (item 6b),
and `frameStats.presentMode` names the live path:

- **Shared texture (`sharedTexture`).** When the worker's D3D12 device sits
  on the window's adapter, `crates/nsh-render-wgpu/src/present/shared_texture.rs` builds
  a configurable pool of targets (default 3, range 2..=8 via
  `WgpuOptions::with_slots`) the way the spike established: a
  `D3D12_HEAP_FLAG_SHARED` committed resource created in the COMMON state, its
  NT handle exported, and the resource adopted back into wgpu with
  `texture_from_raw` + `create_texture_from_hal`. Two shared fences order a
  frame: the worker signals `produced` once the frame's writes are submitted,
  the window's D3D11 context waits on it, copies the frame into a window-owned
  texture it wraps with `CreateBitmapFromDxgiSurface`
  (`D2D1_BITMAP_OPTIONS_NONE`) and signals `consumed` in that same submission:
  nothing in the window reads the shared texture after the copy, so the worker
  may render into the slot again at its next tick, and a later paint redraws
  the window's copy. The worker renders into a slot only after `consumed`
  passed the frame that last filled it — the Windows counterpart of the Apple
  presenter's `IOSurfaceIsInUse` check. The presenter opens as many shared
  textures as the pool provides, never blocks the frame path on a busy slot
  (dropping and counting unready frames instead), and records per-stage
  timings (`adopt`, `wait`, `draw`, `commit`, `consume`, whole presenter
  `~0.25 ms` measured). A driver that refuses a shareable render target is
  retried with simultaneous access, then with a private render texture copied
  into the shared one, the ladder the spike validated.
- **CPU upload (`upload`) / test readback (`readback`).** CPU sources use
  `nsh_render::cpu::shared`, which performs the framework's single upload into
  presentation memory (`PresentMode::Upload`). `Frame::Readback` (a cached
  `ID2D1Bitmap1`) exists only under the test-only `readback-frames` feature;
  a native GPU source whose device cannot export or lands on another adapter
  reports `FEATURE_UNAVAILABLE` rather than silently falling back to readback.

Adapter agreement is the precondition, so the domain is pinned to the host's
DXGI LUID and the worker's device is created on the first `draw` — the first
moment the LUID is knowable. The presenter opens a pool on the first shared
frame and answers through the pool's `Handshake`: a pool it cannot open
(another adapter, a device replaced mid-flight) makes the worker rebuild once
before failing explicitly rather than leaving the viewport blank. Adopted
textures are raw D3D12 resources, so a generation clears its slots before
dropping the device that adopted them — the drop order the spike crashed on.

Composed presentation is the default. `NativeComponent::composed` makes
the window stack a DirectComposition visual for the viewport instead of
drawing it into its surface, and `placed` hands that visual the frame's
placement — the transform, the rounded-corner clip, the ancestors' clip and
the placement's opacity — so a viewport that moves, resizes, fades or is
covered repaints only itself. The frames go into a
`CreateSwapChainForComposition` swap chain on the viewport's own D3D11
device (two buffers, a `D2D1Bitmap1` target on buffer 0 re-used across
frames, `Present(0, DXGI_PRESENT(0))` after the draw), and the visual shows
it with `SetContent`: nothing is copied into the window and no child `HWND`
is involved. Page content drawn after the viewport is arranged in a
composition layer above the visual, so menus, dialogs and overlays draw over
the viewport instead of under a child window's airspace.
`NSH_RENDER_NO_COMPOSE` keeps the drawn path. A composed device loss —
`DXGI_ERROR_DEVICE_REMOVED`, `DXGI_ERROR_DEVICE_RESET`, `D2DERR_RECREATE_TARGET`
or a non-`S_OK` `ID3D11Device::GetDeviceRemovedReason` — rejects the worker's
shared pool, detaches the visual's content and drops the target, latency
token, swap chain and devices, so the next placement rebuilds them and
`track_host` sees the new device identity and re-handshakes the pool. The
rebuild is bounded (backoff between attempts, then one
`ERR_NSH_RENDER_RECOVERY_EXHAUSTED` error) rather than retrying every paint
forever. The window's DPI is read from
the process's first visible window, because the host's `Placement` is in
window pixels and carries no scale: a process whose viewports live in
windows on displays of different scales would read the wrong one.

Both paths share the rest of the presenter: the drawn path's
`NativeComponent::draw` draws into the view's bounds at the window's DPI,
stretching the last content across a resize until the first frame at the
new size arrives; props,
commands, animated values, the `wheel` scroll input and the pointer commands
the TSX side forwards match the macOS host; `frameStats`/`error`/business
events forward identically (`stats_json` is shared with macOS in
`crates/nsh-render-core/src/protocol.rs`), frames of a superseded device generation are
dropped at the sink (`FrameGate`), and
`NSH_RENDER_CAPTURE`/`NSH_RENDER_CAPTURE_AFTER` write one presented frame as
a PNG — the only verification without a desktop session. The demo registers
the same neutral scene as `dcc.viewport` through
`#[native_components(windows)]`; the wgpu backend's Windows default is
`wgpu::Backends::DX12` (only a D3D12 device can share textures with the
D3D11/D2D host, and `WgpuOptions::backends` stays the escape hatch), and
`deviceReady` reports the granted backend,
the adapter and its LUID (`{domainId, backend, adapter, adapterLuid,
generation, zeroCopy}`). `zeroCopy` describes the pool the generation built
when it became ready; `presentMode` stays the live answer.

**Remaining.** Two paths remain verified by construction rather than a
multi-GPU run: adapter mismatch handling and long-run teardown. Per-window
DPI (`Placement` carrying scale) and per-view visibility callbacks are
**deferred (upstream)** until `vendor/nsh` exposes them.

### 6b. A zero-copy frame contract — done

**Goal.** A native build has no way to name a CPU-readback frame, so a GPU
source cannot quietly hand the presenter pixels; a CPU source pays exactly
one framework-owned upload.

**What exists.** On Apple and Windows, `Frame::Readback` is compiled only
under the test-only `readback-frames` feature and a native build has one
platform variant (`Frame::Surface` or `Frame::Shared`); on Linux it is the
portable GTK presenter's path (`readback` for a GPU source, `upload` for a
CPU source). `nsh_render::cpu::surface` / `cpu::shared` / `cpu::frame` write a
CPU source's pixels into presentation memory once and return the frame;
`PresentMode::Upload` and `readbackBytes` report that copy, while a GPU
source reports `iosurface`/`sharedTexture` with zero bytes. The macOS and
Windows presenters now write `presentMode`,
`readbackBytes`, the target extent and the generation from the frame they
actually received. The wgpu backend no longer falls back to a readback pool:
a target it cannot export is `FEATURE_UNAVAILABLE`. `SourceCapabilities::new`
keeps the caller's kinds instead of unioning `READBACK`, so a declaration
names only what the source produces. `examples/vulkan-source` demonstrates
both GPU paths — `IOSurface`, shared D3D12 and Linux `Frame::DmaBuf` — and,
when the host attaches a pool, the Stage 2 host-owned path on macOS,
Windows and Linux (including Stage 2 DMA-BUF import), and
`examples/minimal-source` / `examples/vello-source` use the CPU helper.

**What remains.** Stage 2 host-owned targets have landed (item 16): a CPU
source attached to a host pool writes the mapped slot directly, so the upload
copy above is the stage 1 fallback only. On the web, zero-copy presentation
over the canvas is **landed** as part of Stage 2: the page's
`nsh-render.surface` component (NSH 0.9 `player.registerComponent`) supplies
the `<canvas>`, and a GPU source presents through `TargetHandle::WebCanvas`
with `readbackBytes` 0 (`docs/design/web-canvas.md`). Stage 1's PNG
`<Image>` path remains the automatic fallback when no `web.host` is
configured.

### 7. Linux presenter and capability negotiation — partial (Phase 2; software complete)

**Goal.** Start with the portable readback path (RGBA frame →
`GdkMemoryTexture` → GTK snapshot), then Vulkan external memory, DMA-BUF,
EGL images, sync file descriptors and GSK/GTK renderer capability
detection. GTK and wgpu may not share a device or even a graphics API, so
the readback path stays as an explicit capability-negotiated path alongside
`Frame::DmaBuf`.

**Today.** Upstream `vendor/nsh` already ships `nsh-platform-linux`, and
`crates/nsh-render-linux` now presents `Frame::Readback` through GTK 4: a
native component (`Components` / `NativeComponent`) hosts a leaf `RenderWidget`
that snapshots a `GdkMemoryTexture`, a coalescing mailbox hands worker frames
to the GTK main context, a frame-clock tick callback drives driven sources,
and GTK event controllers forward pointer, scroll, key, focus and text/IME
input (`IMMulticontext` commit/preedit/cancel, with printable key presses
committing text when no chord is held). Pen input reports pressure, tilt and
side buttons on pointer id 1, and each active touchscreen sequence is a
contact with its own pointer id from 2; focus and visibility loss cancel
held buttons and touch contacts and release the capture. The
wgpu backend builds a Vulkan-exported DMA-BUF target pool on Linux when
the device enables `VK_EXT_external_memory_dma_buf`/`VK_KHR_external_memory_fd`
and the format is exportable (raw `VkImage`/dedicated allocation exported via
`vkGetMemoryFdKHR`, wrapped back with `wgpu-hal`; `PresentMode::DmaBuf`,
`readbackBytes` 0) and falls back to its portable CPU-readback target pool
otherwise (`PresentMode::Readback`; a CPU source through
`nsh_render::cpu::frame` reports `Upload`). When the display advertises DRM
format modifiers and `VK_EXT_image_drm_format_modifier` is enabled, the
producer exports a display-advertised tiled modifier; otherwise it exports
linear. Explicit sync-fd handoff is wired end to end: the worker exports a
`VK_KHR_external_semaphore_fd` `SYNC_FD` for a frame and attaches it to the
DMA-BUF frame, and the GTK presenter imports it on each plane with
`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`, falling back to polling the fd with a timeout
when the ioctl is unavailable. A rejected format or import triggers the
presenter's RGBA8/BGRA8 fallback negotiation before the worker settles on CPU
readback. `SourceCapabilities::dma_buf()` declares both DMA-BUF and the
readback fallback. A stage 2 `LinuxTargetPool` hands CPU sources host-owned
RGBA8 `CpuPixels` slots and DMA-BUF-capable GPU sources host-owned
`TargetHandle::DmaBuf` slots allocated through dynamically loaded
`libgbm.so.1` on a DRM render node (or linear `/dev/udmabuf` as the headless
fallback), accepting `TargetSync::Ready` or forwarding a `TargetSync::SyncFd`
on the presented frame; `HostTargets` imports those DMA-BUF slots into wgpu and
`vulkan-source` imports them into its own Vulkan device. `nsh-render` wires the Linux platform crate into
`components!`, `register_scene`, `register_wgpu_scene` and `register_renderer`;
`dcc-demo`, `minimal-source`, `vello-source` and `vulkan-source` compile and
run on Linux.
`FrameKinds::DMA_BUF` / `PresentMode::DmaBuf` now have the `Frame::DmaBuf`
variant (`DmaBufFrame` / `DmaBufPlane`), and the GTK presenter imports such
frames through `GdkDmabufTexture` after checking the GSK renderer and
`GdkDmabufFormats` fourcc/modifier support, reporting `DmaBuf` with
`readbackBytes` 0 and capturing through `GdkTextureDownloader`; unsupported
imports report `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, leave the previous
frame on screen and signal the source to fall back to CPU readback (the wgpu
worker switches its target pool to the readback plan). The presenter also
handles mouse button chords, pen/touch edge cases, key repeats and
post-transition modifiers, fractional surface scale and pinch/rotate
gestures. Pause-when-clean clocking has landed: a driven source whose
`needs_tick()` turns false stops the GTK frame-clock callback until a wake
listener schedules an idle callback that re-arms it. The GTK `GdkDmabufTexture`
success path is covered by a `/dev/udmabuf`-backed RGBA8 frame test under
Xvfb (GSK GL renderer) that checks the `dmaBuf` statistics and the pixels
captured from the imported texture. The Linux CI job also runs the wgpu/Vulkan
suites under Xvfb with lavapipe, including `tests/linux_dmabuf_stress.rs` (fast
shared-domain format-fallback/sibling-isolation and retained-delivery
resize/wraparound/device-loss recovery tests plus an ignored extended soak) and
`LinuxTargetPool` concurrent resize/acquire/submit stress across generations
for CPU and DMA-BUF pools.

**Remaining.** Real hardware validation on AMD/Intel/NVIDIA GPUs under
Wayland and X11 compositors (GTK4 GSK DMA-BUF import with explicit sync-fd on
physical GPUs) remains the final hardware-only check beyond headless Xvfb +
lavapipe CI. The software paths — producer, modifiers, sync-fd, GTK import,
Stage 2 CPU/DMA-BUF pools and `vulkan-source` export/import — are landed.

### 8. Render target capability protocol — implemented (Phase 1)

**Goal.** Negotiate output format, alpha mode, color space, HDR, sample
count, depth/stencil, render scale, maximum target size, transparent
background and readback support. Keep the split explicit: the scene owns
HDR targets, depth, MSAA, picking, shadow maps and post-processing;
`nsh-render-wgpu` owns the final single-sampled present target, its color space,
its alpha mode and the composition.

**Today.** The split exists in full. The host owns the final
single-sampled target and picks its format per platform — BGRA8 sRGB or
RGBA16Float extended-linear-sRGB on Apple, RGBA8 or RGBA16Float on
Windows — and enforces a maximum target side; a `WgpuScene` owns its
depth buffer, and a neutral `Scene` gets one from
`nsh-render-scene-wgpu`. The negotiation contract lives in
`crates/nsh-render-wgpu/src/capabilities.rs`: the application states
`RenderOptions` (sample count, color space, alpha mode and, on Windows, an
adapter LUID), the wgpu backend maps them onto a `TargetPreference` in
`WgpuOptions::target`, and the domain resolves it into the
`TargetCapabilities` it actually grants — provisionally from the
platform's declaration at creation, then re-resolved from the adapter's
real format features when the device is created. It is queryable as
`WgpuDeviceDomain::capabilities` and `WgpuContext::capabilities`, with
`target_format()` and `sample_count()` reading the granted values as the
single source of truth. The display half of the negotiation has its own
declaration: a renderer states `SourceCapabilities` — the frame kinds it
can produce on this platform (`FrameKinds`), its preferred `PresentMode`,
the preferred representation's `FrameFormat`, the frames' `ColorSpace` and
their `AlphaMode` — the host asks before paying for a handoff, and
`WgpuDeviceDomain::frame_capabilities` derives the wgpu backend's
declaration from the granted target capabilities. `copy_source` is a
capability; each pool requests `COPY_SRC` only when it actually copies —
the CPU-readback presenter does every frame, the IOSurface and
shared-texture presenters do not, and picking reads the scene renderer's
own on-demand id target. A preference the platform cannot grant is
downgraded with a spelled-out reason in a stable order and reported once
per worker as a `targetChanged` event, never silently substituted.

HDR is a granted `Rgba16Float` target: an IOSurface in
`kCVPixelFormatType_64RGBAHalf` tagged extended linear sRGB, or a D3D12
`R16G16B16A16_FLOAT` shared texture and composition swap chain with
`DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709`. MSAA keeps the presentable
surface at one sample and renders through a multisampled attachment that
resolves into it; the on-demand id pass uses its own single-sample depth,
so picking stays exact. Premultiplied alpha is granted on every presenter:
macOS makes the layer non-opaque, Windows clears the composition target
to transparent and draws premultiplied, and the web host un-premultiplies
before PNG encoding. `renderScale` (clamped to `0.25..=2.0`) folds into
the physical extent and the effective scale the scene sees, so a pick
stays pixel-exact at any scale.

**Remaining.** Per-platform capability detection beyond the wgpu format
features (the D3D shared-texture format set and DMA-BUF modifiers), and
wide-gamut color spaces beyond extended linear sRGB. Target capability
negotiation now also travels through Stage 2's `TargetDescription`/`TargetHint`
(`docs/design/target-handoff.md`, item 16): the host grants the shape it can
show and the source treats it as the authority.

### 9. Picking and asynchronous queries — done

**Goal.** An object id buffer plus normal/depth/UV buffers, asynchronous
readback, request ids matched to results with the camera and viewport
generation, stale results dropped, box select, hover pick and per-viewport
picking. Calls must not block the UI or the render thread: a
`pick(request_id, x, y)` that answers later on the render worker with the
request id, against the generation that owed it.

**Today.** Picking is a runtime service on the neutral vocabulary.
`Frame::draw` returns a `DrawId` (dense from 0 in draw order, valid for
that frame only; lines are not pickable), `Frame::pick(request_id,
position)` records a pick in logical points, and the backend answers it
exactly once through `Scene::picked(PickResult)` on the render worker —
there is no wire event, because the scene is the consumer of a pick. The
id pass runs only for a frame that owes one. `nsh-render-cpu` rasterises
the draw list a second time into a `u32` id buffer with the same triangle
rasteriser and depth test, and allocates it only when a pick is owed; a
hidden or zero-sized software view still asks the scene for the one frame
that records a pick and answers `None`. `nsh-render-scene-wgpu` renders an
on-demand `R32Uint` id target depth-tested against the colour pass's depth
(`Equal`, no depth writes), and `nsh-render-wgpu` copies the one texel each
pick needs through the existing asynchronous readback service
(`crates/nsh-render-wgpu/src/texel_readback.rs`) and drops a result whose
generation is no longer current. The id target asks for `COPY_SRC`; an
IOSurface target and the shared texture the host shows no longer do,
because nothing copies them, while the CPU-readback presenter's target
does every frame (as does a copy-mode shared frame's private render
texture, which is copied into the shared texture). The asynchronous
readback service itself is unchanged and stays available to custom
`WgpuScene`s. The demo's native viewports pick through the runtime
(`Picking::Runtime`); the web host keeps the scene's CPU ray-versus-cube
fallback (`Picking::Local`) because its pointer protocol carries deltas
rather than positions, and `NSH_RENDER_PICK_AT=x,y` still runs that ray
test on the first frame and logs the id for unattended verification.

`Frame::pick_hover` coalesces the frame's one hover pick, `Frame::pick_box`
answers every covered draw in sorted order, and `Frame::pick_query` requests
the auxiliary `depth`, `normal` and `uv` channels with an optional
application camera-generation tag that the answer echoes. `Mesh::with_uvs`
supplies texture coordinates without changing `Mesh::new`, and
`SelectionCoordinator` arbitrates competing picks across viewports by
superseding older tokens. `nsh-render-cpu` rasterises the requested channels
into buffers allocated only for that frame, `nsh-render-scene-wgpu` allocates
its normal/UV/depth pick targets strictly on demand, and the web runtime now
performs the same GPU id-pass and auxiliary copies into pooled staging
buffers instead of answering every pick empty.

**Remaining.** Nothing in the Phase 1 scope. Custom shaders, textures and
several passes per frame remain deliberately outside the vocabulary (item 8
and the `WgpuScene` escape hatch).

### 10. A complete input model — done

**Goal.** Pointer capture, left/middle/right buttons and their state,
modifiers, keyboard focus and keymap, trackpad pinch, touch, pen pressure
and tilt, multi-finger gestures, points-to-physical-pixels conversion, and
input tagged with the camera generation. Middle-drag pan, alt-orbit, box
select and gizmo dragging all depend on these.

**Today.** `RenderInput` (`crates/nsh-render-core/src/input.rs`) carries full
pointer transitions (phase, logical position and delta, the button a
transition belongs to and the held-button mask, modifiers, pointer id and
device, pressure and tilt), hover and enter/leave, scroll with modifiers, a
pinch gesture with rotation, key transitions on a portable keymap, text and
input-method composition (`TextPhase::{Commit, Preedit, Cancel}`), and focus
and capture notifications; positions are logical points and convert to
physical pixels through `WgpuContext::scale_factor`, and a camera generation
travels as `RenderUpdate::CameraGeneration`. `UpdateQueue` coalesces only
adjacent moves of one pointer with identical buttons, modifiers and device,
collapses adjacent camera generations, and treats text and IME updates as
barriers. The macOS host (`crates/nsh-render-macos/src/view.rs`) forwards
AppKit left, right, middle and numbered button events with capture on down
and release on up, tracking-area hover and enter/leave, `flagsChanged`
modifier transitions, `keyDown`/`keyUp` through the portable keymap, the
magnify and rotate gestures as pinch phases, pressure and tilt, and — through
`NSTextInputClient` — an input method's committed, marked and cancelled text.
AppKit's indirect trackpad touches arrive as touch pointers with one
`PointerId` per contact. It cancels every held button and the capture when
the window resigns key, the view is hidden or leaves its window, and
reports focus on the window's key-status changes. The demo orbits on
Alt+left drag (a plain left drag past the click threshold orbits too),
pans on middle drag, zooms on wheel and pinch, and selects on click. The
Windows and web hosts share `nsh-render-component`'s `PointerAdapter` (hover,
chords, capture, pen pressure/tilt, device and pointer identifiers) and its
portable `keymap.rs` (DOM, Win32 and portable key names plus `text`, `focus`
and `pinch` commands); the web viewport maps two-finger gestures and
Ctrl+wheel pinch onto the same scroll input (`examples/dcc-demo/App.tsx`).

**Remaining.** Nothing in the Phase 1 scope. The interactions this model
enables — box select, hover pick and gizmo dragging — have their inputs; a
gizmo itself belongs to the application.

## P2 — Developer experience and scale

### 11. Registration and declaration layer — done

**Goal.** An app writes only a `Scene` (or `WgpuScene` / `Renderer`) and its
business props/events. This covers a single cross-platform registration macro,
a shared TSX wrapper for the viewport, shared `paused`/`renderScale`/`frameRate`
props, shared `onError`/`onFrameStats` events, generated TypeScript
declarations, a capture API and a reset/recovery API.

**Today.** `components!` in `crates/nsh-render` lets an application declare
one registration body at the crate root and expands to the Linux, macOS, iOS
and Windows `#[native_components(...)]` entries plus
`__nsh_render_components_web` for wasm, without naming any `nsh-platform-*`
crate. `register_scene`,
`register_wgpu_scene` and `register_renderer` are all wired through it
(`register_renderer` works on Linux, macOS, iOS, Windows and web).
`ts/render-component.ts`
provides the shared `renderComponent` TSX helper — merging the host's
`paused`/`frameRate`/`renderScale` props and all seven host events
(`deviceReady`, `deviceRecovered`, `overloadRecovered`, `targetChanged`,
`frameStats`, `captureReady`, `error`), and mounting BYOR sources on the web
through `RenderHost` and `<Image>`. Both `examples/dcc-demo` and
`examples/minimal-source` use it. `NSH_RENDER_CAPTURE` provides
environment-variable capture.

`register_scene` now works on the web too: the facade wraps the neutral
scene in `PlainWebScene` over a lazily constructed `WebSceneRuntime`, so one
registration body compiles on Linux, macOS, iOS, Windows and wasm. (`dcc-demo`
still keeps a separate `WebHost` on wasm only for its camera-status readout and
placeholder selection, not for registration.)

The declaration layer is generated and checked:
`nsh_render_core::protocol::typescript_declarations` emits the host props,
events, commands and stats block that `ts/render-component.ts` embeds
verbatim, and a workspace test fails when the file drifts. The public
capture and reset/recovery APIs have landed too: `commands::CAPTURE` returns
PNG bytes or writes a path through `captureReady` on macOS, Windows, Linux
and the web without `readback-frames`; `SourceView::reset`/`recover` and the
shared `reset`/`recover` host commands are public, with the wgpu worker's reset
non-blocking even on a full update channel.

**Remaining.** None in the Phase 1 scope. All three host props
(`paused`/`frameRate`/`renderScale`) have landed on every host.

### 12. Resource loading and hot update — done

**Goal.** Asynchronous mesh and texture upload, incremental document
revisions, shader hot reload, asynchronous pipeline compilation, caches
shared between viewports, GPU resource eviction, a memory budget, large
loads that never block the UI, and cancellation when a scene is destroyed.
Cache keys should name device generation, resource id and content revision.

**Today.** The domain-wide typed cache (`crates/nsh-render-wgpu/src/device/cache.rs`)
is keyed by `(device generation, resource id, revision)`. Creation runs
outside the cache mutex with a per-key in-flight claim, so concurrent
viewports share one build without serialising unrelated resources. An
optional `WgpuOptions::memory_budget` evicts the least recently used
unreferenced entries and never pulls a resource out from under a live
frame. `shared_resource_async` runs a creation on a bounded background
loader, stamps it with its generation and discards it when that generation
is superseded or the owning context is cancelled. `reload_resource` and
`create_shader_checked` capture device validation: invalid WGSL becomes one
`RenderEvent::Error` while the previous valid revision stays cached, so a
bad hot reload never loses the device. `next_resource_revision`,
`evict_resource` and `clear_unused_resources` complete the API.

**Remaining.** Incremental document revisions are the application's own
model; cancellation is per-context and per-generation rather than a token
an application holds.

### 13. Statistics, diagnostics and profiling — done

**Goal.** CPU update time, encode time, GPU time, readback time, present
latency, frame-pool occupancy, target bytes, readback bytes, device
generation, presenter mode, adapter information, render scale and physical
size. The presenter mode must be visible — IOSurface, shared texture,
DMA-BUF or CPU readback — so a readback path is never mistaken for
zero-copy.

**Today.** `RenderStats` reports the frame counters (submitted, displayed,
coalesced, rendered and tick-skipped frames), the tick interval and the
measured frame rate, plus the facts that decide what those numbers mean:
the presenter mode (`presentMode`: IOSurface, shared texture, DMA-BUF,
upload or CPU readback), the device generation, the target's physical size
and bytes, the configurable target pool's slot count (`poolSlots`, 2..=8) and
in-flight slots, the bytes copied to the CPU per frame (`readbackBytes`, 0 on
the zero-copy path), and the per-second update/encode/present/slot-cycle
timings with their maxima. On Windows, the presenter also tracks per-stage
timings (`adopt`, `wait`, `draw`, `commit`, `consume`) and non-blocking skip
counters. Stats reach the app as `frameStats`
(`crates/nsh-render-core/src/stats.rs`, `crates/nsh-render-core/src/protocol.rs`,
`crates/nsh-render-wgpu/src/worker/pacing.rs`), and the same window is logged
by the worker's pacing line. `deviceReady` reports the domain id, backend,
adapter name, LUID (Windows), zero-copy status and generation.

GPU time comes from opportunistic timestamp queries (`gpuMs`, `gpuMsMax`,
`gpuMsP95`; zero without the adapter feature, and device creation never
fails for it). A `WgpuScene` can bracket named passes with
`WgpuTarget::timestamp_writes`; the profiler collects one ring per target
slot in submission order and the pacing line reports the last frame's
per-pass times. Each timing phase keeps a bounded allocation-free sample ring
for `encodeMsP95`/`presentMsP95` (and `p50`/`p99` in the pacing line), and
the snapshot carries `renderScale`, `sceneReadbackBytes` (the scene's own
pick and auxiliary copies, kept separate from the presenter's
`readbackBytes`) and `cacheBytes` (the shared revisioned cache's tracked
size across the domain).

**Remaining.** Per-scene breakdowns. Per-pass GPU timings are collected (and
logged from the pacing line); histograms are not kept, and the percentiles
come from the bounded rings.

### 14. Automated verification — partial

**Goal.** Protocol tests (update order, queue overflow and recovery,
destroying one of several viewports, resize storms, stale frames, device
and presentation generations, nothing rendered while hidden, backpressure
that does not block the UI), real-render tests (golden images, several
viewports, different DPIs, resize, camera and input, material switching,
capture and export, device loss, long runs, stable GPU memory), and
performance baselines (one versus four viewports, 1080p and 4K, on-demand
versus continuous, zero-copy versus readback, UI responsiveness with a busy
GPU, CPU/GPU/memory and frame-pool high-water marks).

**Today.** `scripts/verify.sh` runs a 27-step local matrix (format, clippy
with `-D warnings`, the workspace tests, docs, demo host check, facade feature
matrix, Windows, wasm and iOS cross-checks, dependency-direction and
vocabulary-free guards, no-`readback-frames`-in-apps guard, and app packaging
checks for all four examples). Unit and integration tests cover queue coalescing, overflow and
ordering (`crates/nsh-render-core/src/update.rs`), concurrent device and
resource sharing (`crates/nsh-render-wgpu/src/device/domain.rs`), IOSurface
target allocation, credit backpressure (`tests/credits.rs`), device-loss
recovery, and — with an injected clock (`crates/nsh-render-wgpu/src/clock.rs`
and `worker/mod.rs`) — the frame clock: same-vsync de-duplication,
one-timestamp fan-out to two viewports, on-demand and continuous rendering,
the domain and per-viewport frame-rate caps, invisible and zero-sized
viewports, the stall valve, and `Wake` reaching a hidden worker.
`nsh-render-cpu` renders the neutral vocabulary into a committed golden image,
and `crates/nsh-render-wgpu/tests/{neutral_parity,pick_parity}.rs` verify both
rendered pixels and picking parity against the real wgpu runtime.
`scripts/smoke-macos.sh`, `scripts/smoke-windows.ps1`,
`scripts/smoke-linux.sh` and `scripts/smoke-web.sh` exercise the real macOS,
Windows, Linux and headless Chrome CDP paths end-to-end, and the six-stack
integration benchmark (`docs/design/render-integration-benchmark-results.md`)
establishes the first cross-stack performance baseline on macOS and Windows.

The Phase 1 stress suites now run with the workspace tests:
`worker/tests/multi_viewport.rs` drives four viewports on one device domain
(shared revisioned cache, independent `frameRate`/`renderScale`/visibility/
reset, destroying one while three continue, and a domain-wide loss recovering
every survivor); `worker/tests/resize_storm.rs` interleaves rapid resize,
scale-factor and render-scale changes with ticks and pick readbacks;
`worker/tests/loss_storm.rs` forces rapid losses to prove per-generation
cache invalidation, `RECOVERY_EXHAUSTED`, and the `stable_for` budget reset.
`tests/bench_regression.rs` keeps 1,000 and 10,000 built-in draws batched,
cached and under a per-draw CPU budget, and `tests/soak.rs` (ignored during a
normal run and opt-in locally) sustains multi-viewport render, resize, pick
and cache churn across periodic device losses with slot and memory bounds. `worker/tests.rs` also proves a
resize arriving while slots are in flight is deferred rather than attached at
a mismatched extent, and that a device lost mid-readback is dropped without
taking the worker down. On Linux, `tests/linux_dmabuf_stress.rs` adds two fast
shared-domain DMA-BUF regression tests (format fallback with sibling isolation
and retained-delivery resize/slot-wraparound/device-loss recovery) plus an
ignored 3-viewport extended soak, `nsh-render-linux/src/targets.rs` stresses
concurrent `resize()` with acquire/submit/drop-without-submit across
generations for CPU and DMA-BUF pools, and CI runs the wgpu/Vulkan suites
under Xvfb with lavapipe and `--test-threads=1`.

**Remaining.** Automated performance tracking across configurations (one
versus four viewports, 1080p and 4K, on-demand versus continuous, zero-copy
versus readback, UI responsiveness under a busy GPU) and memory high-water
reporting; the soak is an opt-in job rather than a scheduled one.

### 15. Built-in scene throughput and driven pacing — done

**Goal.** Bring the built-in neutral `Scene` renderer and driven presenter
path out of the microsecond-per-draw regime surfaced by the six-stack
benchmark (`docs/design/render-integration-benchmark-results.md`): eliminate
per-draw mesh cloning and content hashing, support handle-based geometry and
batched/instanced submission, and remove driven-mode pacing overhead so a
60 Hz driven viewport scales cleanly beyond tens of draws.

**Today.** Geometry has a stable identity: `Mesh::id` is assigned once at
construction and `nsh-render-scene-wgpu` keys its per-generation mesh cache
by it, so a draw never clones or content-hashes a mesh (`Mesh::id` /
`MeshData`, `crates/nsh-render-scene/src/lib.rs`). Per-draw records live in
one reusable storage buffer (96-byte entries, indexed by instance) instead of
per-draw uniform allocations, lines stream through one reused vertex buffer,
and consecutive draws of the same mesh and shading become one instanced draw
call in the colour pass and the reverse-order id pass. `Frame::draw_instanced`
and `Frame::clear_for_reuse` keep the frame allocation flat. The driven path
no longer pays the synchronous main-queue hand-off or the fixed completion
poll: a coalescing mailbox presents a superseded frame at once, the
completion callback wakes the worker, and a clean viewport pauses its display
link (items 2 and 4). The regression guard
(`crates/nsh-render-wgpu/tests/bench_regression.rs`) prepares and records
1,000 and 10,000 same-mesh draws in a single instanced call at roughly
`0.1–0.2 µs` per draw on the development Mac — three orders of magnitude
inside the old `8–20 µs` — and `tests/wp1_throughput.rs` proves the id pass
keeps one draw per instance with the mesh uploaded once.

**Remaining.** The eight-draw cuboid scene's fragment cost, rather than CPU
submission, is now the practical limit; deeper per-draw geometry variety
(different meshes per draw) batches as runs, not globally, and a future
sorting/binning pass could merge runs at the cost of submission order.

## P3 — BYOR architecture evolution and platform reach

### 16. Host-owned render targets (Stage 2) and BYOR ecosystem — partial (Phase 2 / Phase 3 / Phase 4)

**Goal.** Invert presentation memory ownership from source-owned pools to
host-owned render targets (`docs/design/target-handoff.md`), and establish
`nsh-render` as the standard zero-copy host for external engines. A source
acquires an `AcquiredTarget` from `ViewBinding::targets`, draws into the host's
native handle (`IOSurfaceRef`, `ID3D12Resource`, mapped `CpuPixels`, or the web
`TargetHandle::WebCanvas` surface), and submits a `TargetCompletion` with its
fence and generation.

**Today.** Stage 2 is implemented on macOS and iOS (through the shared Apple
core), Windows, Linux, the CPU backend and the web:

- **Contract** (`nsh-render-core/src/targets.rs`): `Targets`,
  `TargetDescription`, `TargetHint`, `AcquiredTarget`, `TargetHandle`,
  `TargetCompletion`, `TargetSync`, `TargetLease`, plus
  `ViewBinding::targets` and `Renderer::target_hint`. Linux adds
  `TargetHandle::DmaBuf` and `TargetSync::SyncFd`. The stage 1 `FrameOutlet`
  and `Frame::Surface`/`Frame::Shared` paths remain untouched.
- **macOS / iOS** (`AppleTargetPool`): generation pools of `IOSurface` slots; a CPU
  source maps one with `IOSurfaceLock` and writes BGRA8 rows directly. The
  worker reports completion off the main thread through
  `queue.on_submitted_work_done`; the coalescing mailbox presents the target
  without the main thread ever waiting.
- **Windows** (`WindowsTargetPool`): a generation is backed by D3D11 shared
  textures and two shared fences for a GPU source — the D3D12 worker opens the
  NT handles, renders and signals `produced`, and the D3D11 host waits on the
  GPU before its copy and signals `consumed` — or by pre-allocated RGBA8
  `CpuPixels` slots for a CPU source, which the host uploads into its snapshot
  with one synchronous `UpdateSubresource`. The source's preferred
  presentation mode picks the backing.
- **Linux** (`LinuxTargetPool`): CPU sources get host-owned RGBA8 `CpuPixels`
  slots; a DMA-BUF-capable GPU source gets `TargetHandle::DmaBuf` slots
  allocated through dynamically loaded `libgbm.so.1` on a DRM render node
  (display-advertised modifiers via `gbm_bo_create_with_modifiers2`, linear
  fallback) or `/dev/udmabuf` as the headless linear fallback. Submission
  accepts `TargetSync::Ready` or `TargetSync::SyncFd`; the pool duplicates and
  validates the slot's plane descriptors into a `DmaBufFrame` (forwarding the
  sync fd) through the host's `FrameOutlet`.
- **`nsh-render-wgpu`** (`HostTargets`): a per-slot import cache keyed by
  `(size, format, sample_count)`, rebuilt on a `pool_generation` bump; MSAA
  renders into a cached multisampled attachment and resolves into the host's
  single-sampled target. On Linux it imports host DMA-BUF planes into a
  `wgpu::Texture` through Vulkan external memory (`VK_EXT_external_memory_dma_buf`
  / `VK_KHR_external_memory_fd`), honoring DRM modifiers when
  `VK_EXT_image_drm_format_modifier` is enabled, with acquire/release barriers
  and optional sync-fd completion.
- **Web** (`WebTargetPool`): the page's `nsh-render.surface` component (NSH 0.9
  `player.registerComponent`, `ts/web-host.js` / per-app `web-host.js`)
  creates a host-owned `<canvas>` and drives visibility with a browser
  `IntersectionObserver`. A GPU source receives
  `TargetHandle::WebCanvas { surface_id }`, resolves it with the public
  `nsh_render_web::canvas_for_surface` and presents through a `wgpu::Surface`
  on the domain's shared `GPUDevice` — 4× MSAA resolve, `readbackBytes` 0,
  `PresentMode::WebGpuCanvas`, captures only on demand. A CPU source writes a
  reusable RGBA8 buffer that the pool puts on a 2D canvas with one
  `putImageData` (`PresentMode::Upload`). Without a `web.host` module the
  presenter keeps the stage 1 `<Image>` + PNG `Blob` URL path.
- **`nsh-render-cpu`** writes `TargetHandle::CpuPixels` directly and rejects a
  source frame whose length is not exactly the granted extent, so a shrink
  resize cannot copy sheared rows.
- **Examples**: `minimal-source` and `vello-source` consume host targets when
  a binding carries them and fall back to stage 1 otherwise. `vulkan-source`
  imports the host target into its own Vulkan device — `IOSurface` through
  `VK_EXT_metal_objects` on macOS, shared D3D12 texture plus a timeline
  semaphore imported from the host's produced fence on Windows, and on Linux
  `TargetHandle::DmaBuf` planes imported into its own Vulkan image memory with
  explicit modifier plane layouts, release/acquire barriers and sync-fd export
  when supported — from a generation-keyed import cache, with the same stage 1
  fallback.
- **Verification**: the crate tests and Stage 2 import paths have run on real
  Windows hardware (NVIDIA RTX 5070 + AMD Radeon iGPU, interactive desktop),
  including a live `dcc-demo` run captured through `NSH_RENDER_CAPTURE`
  (`scripts/smoke-windows.ps1`). On Linux, the fast shared-domain DMA-BUF
  stress tests (`tests/linux_dmabuf_stress.rs`), `LinuxTargetPool` concurrent
  resize stress and `vulkan-source`'s udmabuf Stage 2 import test run under
  Xvfb with lavapipe in CI; real GPU Wayland/X11 compositor validation remains
  the final hardware-only check.

**Remaining.**
- **Phase 2 (Linux BYOR):** the GTK presenter (`crates/nsh-render-linux`),
  `Frame::DmaBuf` with GTK import, the wgpu Vulkan DMA-BUF producer,
  explicit sync-fd handoff, Linux Stage 2 CPU/DMA-BUF targets,
  `vulkan-source`'s Linux DMA-BUF export and Stage 2 import, and the Linux
  stress/soak suites have landed. Real Linux hardware validation on
  AMD/Intel/NVIDIA GPUs under Wayland and X11 compositors remains the final
  hardware-only check beyond headless Xvfb + lavapipe CI (item 7).
- **Phase 3 (upstream gaps):** web zero-copy Route C is **landed**; the
  remaining upstream work is Windows per-view visibility and per-window DPI
  (`nsh-platform-windows`, items 4 and 6), specified copy-ready in
  [upstream-nsh-windows.md](design/upstream-nsh-windows.md).
- **Phase 4 (ecosystem & 1.0):** provide reference BYOR adapters/templates for
  external engines (C/C++ Vulkan/Metal/DX12 via FFI, GPU Vello, Bevy/custom
  engines), retire the stage 1 source-owned compatibility paths after
  migration, and freeze the `1.0` bridge contract.

### 17. Mobile presenters (iOS and Android) — partial (Phase 4)

**Goal.** Extend the zero-copy `Renderer` bridge to mobile Native Shell
hosts once the desktop Stage 2 contract is settled.

**Today.** The **iOS presenter landed** (`crates/nsh-render-ios`): it shares
the Apple IOSurface core (`crates/nsh-render-apple`: `AppleTargetPool`,
coalescing mailbox, CPU upload and capture) with macOS, presents host-owned
`IOSurface`s through `CALayer.contents`, runs a `CADisplayLink` clock that
pauses and reports the viewport hidden on resign-active/background, maps
UIKit direct touches, Apple Pencil pressure/tilt, pinch/hover/scroll gestures
and hardware `UIKey` presses to the portable input model, and is registered
through the facade's `components!` macro on `target_os = "ios"`. The crate is
cross-checked with clippy/docs/tests on the `aarch64-apple-ios-sim` target and
checked for `aarch64-apple-ios`; host tests cover the pure UIKit input mapping
and `nsh-render-apple`'s IOSurface pool/capture. Upstream `vendor/nsh`
supplies `nsh-platform-ios` for the component registry. A real simulator or
device run of the demo remains the hardware-only validation.

**Remaining.**
- **Android (`crates/nsh-render-android`):** Native presenter over
  `AHardwareBuffer` / `SurfaceControl` (with explicit fence handoff),
  Choreographer pacing and touch input mapping.

## Out of scope

Scene graphs, glTF/FBX/USD import, a full PBR material library, BVH,
gizmos, undo/redo, animation, physics, a plugin system and any document
model belong to the DCC application or to separate render crates. The
framework owns scene lifetime, the device and resource context, input and
messages, frame scheduling, platform presentation, recovery and
diagnostics.

## Recommended order

1. **Phase 1 (Short term — Built-in DCC foundation, no upstream NSH changes):**
   **landed.** Built-in `Scene` throughput and driven pacing (item 15); non-blocking macOS
   handoff and pause-when-clean clocking (items 2, 4); Windows composed
   device-loss recovery and web `register_scene` / `device.lost` recovery
   (items 3, 6, 11); real target capability implementations (MSAA, HDR, alpha,
   `renderScale`, item 8), full picking and input (items 9, 10); public
   capture/reset APIs, revisioned resource cache/budget, GPU timestamps and
   storm/soak/regression CI (items 11–14).
2. **Phase 2 (Medium term — BYOR architecture & Linux):** Stage 2 host-owned
   render targets on macOS, Windows (shared textures and CPU `CpuPixels`),
   Linux (CPU `CpuPixels` and DMA-BUF via `libgbm.so.1`/`/dev/udmabuf`), the
   CPU backend and the web **landed** (item 16), with Windows verified on real
   hardware and Linux covered under headless Xvfb + lavapipe CI; the Linux GTK
   presenter **landed** (item 7) with its readback path, the `Frame::DmaBuf`
   zero-copy path, modifiers, explicit sync-fd handoff, Stage 2 DMA-BUF
   targets and stress coverage. Real Linux GPU Wayland/X11 compositor
   validation remains the final hardware-only check.
3. **Phase 3 (Post-public — Upstream `vendor/nsh` coordination):** Web zero-copy
   Route C **landed** via NSH 0.9 `web.host` + `player.registerComponent` and
   Stage 2 targets; the remaining upstream work is Windows per-view visibility
   and per-window DPI (`nsh-platform-windows`), specified in
   [upstream-nsh-windows.md](design/upstream-nsh-windows.md).
4. **Phase 4 (Long term — Mobile, BYOR ecosystem & 1.0):** Android presenter
   (item 17; the iOS presenter has landed); reference external-engine BYOR
   adapters (item 16); Stage 2 cleanup and `1.0` contract freeze.

## Where this leads

The P0 foundation, zero-copy native frame contract (`6b`), Windows
DirectComposition presenter, shared `components!` / `ts/render-component.ts`
declaration layer and six-stack integration benchmark are all in place, and
Phase 1 has closed the built-in foundation gaps (items 8–15): instanced scene
submission with stable geometry identity, coalescing presentation and
pause-when-clean clocking, real picking, input and target capabilities,
public capture/reset APIs, a revisioned resource cache, GPU profiling, and
multi-viewport storm/soak/regression coverage. Stage 2 host-owned render
targets have since landed on macOS, Windows (shared textures and CPU
`CpuPixels`), Linux (CPU `CpuPixels` and DMA-BUF via `libgbm.so.1` /
`/dev/udmabuf`), the CPU backend and the web (zero-copy
`TargetHandle::WebCanvas` over NSH 0.9's `web.host` component); Windows was
verified on real hardware and Linux has headless Xvfb + lavapipe CI coverage.
The Linux DMA-BUF presenter now covers explicit sync-fd handoff, Stage 2
DMA-BUF targets, `vulkan-source` Stage 2 import and stress/soak regression
coverage; real Linux GPU Wayland/X11 compositor validation is the remaining
hardware-only check. The path forward is that hardware validation, the
remaining Windows upstream visibility/DPI gaps
([specification](design/upstream-nsh-windows.md)), and the **long-term**
double-down on `nsh-render`'s real moat — a host-owned, zero-copy BYOR
presentation bridge spanning macOS, Windows, Linux, iOS and web, with Android
as the remaining mobile host.
