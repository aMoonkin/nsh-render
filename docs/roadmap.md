# Roadmap

Rendering a business scene with wgpu as an NSH native component is proven:
on macOS through `crates/nsh-render-macos`, and on the web runtime through
`crates/nsh-render-web`. What separates the current vertical slice from a
component a DCC application can build on is not fancier rendering. It is
device lifetime, cross-platform presentation, resource sharing, frame
pacing, the input protocol, recovery and long-run stability. This document
records that engineering plan.

Each item names its goal, what exists today and what remains, with a status
verified against the code: **done**, **partial** or **not started**.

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
requirements differ — and the memory budget the target structure calls for.
The module boundaries, the wire protocol and the statistics semantics are
now single-source (see `docs/architecture.md`); keep new protocol names in
`nsh-render-core/src/protocol.rs` and new host rules in `nsh-render-component`.

### 2. A truly zero-copy macOS presenter — done

**Goal.** wgpu/Metal renders into IOSurfaces shown as `CALayer.contents`;
three frame slots; `IOSurfaceIsInUse` checks; the displayed texture is
never redrawn; old pools drain on resize; frames coalesce instead of
waiting for the UI; consistent sRGB and color space; readback kept as the
compatibility fallback.

**Today.** `crates/nsh-render-wgpu/src/present/iosurface.rs` allocates three
sRGB-tagged IOSurfaces and wraps each in a Metal texture. The worker in
`crates/nsh-render-wgpu/src/worker/render.rs` reuses a slot only when it is not in
flight, not on screen and `is_in_use` is false; on resize it recreates the
pool only once the old one has drained; when the device is not Metal or a
surface allocation fails it falls back to asynchronous RGBA8 readback.
`crates/nsh-render-macos/src/presenter.rs` sets the surface as the layer's
contents and drops stale frames by serial, so the IOSurface path performs
no per-frame CPU readback or pixel copy.

**Remaining.** The main-queue hand-off is a synchronous dispatch
(`DispatchQueue::main().exec_sync`): with an idle UI it measures ~0.06 ms
per frame, but a busy UI can still stall the render worker; delivery
should become a coalescing, non-blocking hand-off.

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
(the IOSurface→readback fallback is re-evaluated each time), then redraw.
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

**Remaining.** The web runtime has no recovery: `WebRenderHost` renders
one frame per call and the browser owns the WebGPU device-lost promise.
Nothing re-uploads a restored frame into the new generation; presentation
relies on the layer keeping the last one.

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
pending and is retried on the 4 ms completion poll, so a slot freed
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
working while hidden. `frameStats` carries the tick/frame counters, the
tick interval and the measured rate; the demo's status line shows it.
`NSH_RENDER_FORCE_HIDDEN=<ticks>[,destroy]` makes a viewport report itself
hidden every `<ticks>` ticks (and destroys the device at the first hide)
so a real run can show rendering stop, recovery while hidden and resume.

**Remaining.** A visible but idle viewport's link still fires at the
screen's rate — its clean ticks render nothing, but pause-when-clean
clocking is follow-up work. The web runtime keeps its own
`requestAnimationFrame` loop.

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
`register_scene` contract as macOS. Frames take one of two paths, and
`frameStats.presentMode` names the one in use:

- **Shared texture (`sharedTexture`).** When the worker's D3D12 device sits
  on the window's adapter, `crates/nsh-render-wgpu/src/present/shared_texture.rs` builds
  three targets the way the spike established: a `D3D12_HEAP_FLAG_SHARED`
  committed resource created in the COMMON state, its NT handle exported,
  and the resource adopted back into wgpu with `texture_from_raw` +
  `create_texture_from_hal`. Two shared fences order a frame: the worker
  signals `produced` once the frame's writes are submitted, the window's
  D3D11 context waits on it, copies the frame into a window-owned texture it
  wraps with `CreateBitmapFromDxgiSurface` (`D2D1_BITMAP_OPTIONS_NONE`) and
  signals `consumed` in that same submission: nothing in the window reads
  the shared texture after the copy, so the worker may render into the slot
  again at its next tick, and a later paint redraws the window's copy. The
  worker renders into a slot only after `consumed` passed the frame that last
  filled it — the Windows counterpart of the Apple presenter's
  `IOSurfaceIsInUse` check. (Releasing the slot only when a newer frame
  replaced it cost about three vsyncs of turnaround: three slots then held
  53 frames a second instead of 60, while the copy itself is a 2.8 MB GPU
  blit.) A driver that refuses a shareable render target is retried with
  simultaneous access, then with a private render texture copied into the
  shared one, the ladder the spike validated.
- **CPU readback (`readback`).** Everything else: the worker's RGBA8 pixels
  become a cached `ID2D1Bitmap1`, one full-frame CPU copy per frame.

Adapter agreement is the precondition, so the domain is pinned to the host's
DXGI LUID and the worker's device is created on the first `draw` — the first
moment the LUID is knowable; a pin the host disagrees with keeps the device
where it is and that viewport presents through readback. The presenter opens
a pool on the first shared frame and answers through the pool's `Handshake`:
a pool it cannot open (another adapter, a device replaced mid-flight) makes
the worker rebuild, once more as a shared pool and then as readback, so a
refused pool never leaves the viewport blank. `NSH_RENDER_CAPTURE` needs
pixels and therefore asks for readback. Adopted textures are raw D3D12
resources, so a generation clears its slots before dropping the device that
adopted them — the drop order the spike crashed on.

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
`NSH_RENDER_NO_COMPOSE` keeps the drawn path. The window's DPI is read from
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

**Remaining.** Two paths are verified by construction, not by a run: the
mismatch fallback needs a machine whose window and worker land on different
adapters (the test machine has one GPU), and the teardown path needs a long
run. A composed viewport's own device is not rebuilt on device loss yet — the
drawn path recovers through the window's device generation, while the
composed path would stay blank until its window is recreated. Text and IME
input wait for the input model.

### 6b. A zero-copy frame contract — done

**Goal.** A native build has no way to name a CPU-readback frame, so a GPU
source cannot quietly hand the presenter pixels; a CPU source pays exactly
one framework-owned upload.

**What exists.** `Frame::Readback` is compiled only on the web or under the
test-only `readback-frames` feature; a native build has one platform variant
(`Frame::Surface` or `Frame::Shared`). `nsh_render::cpu::surface` /
`cpu::shared` write a CPU source's pixels into presentation memory once and
return the zero-copy frame; `PresentMode::Upload` and `readbackBytes` report
that copy, while a GPU source reports `iosurface`/`sharedTexture` with zero
bytes. The macOS and Windows presenters now write `presentMode`,
`readbackBytes`, the target extent and the generation from the frame they
actually received. The wgpu backend no longer falls back to a readback pool:
a target it cannot export is `FEATURE_UNAVAILABLE`. `SourceCapabilities::new`
keeps the caller's kinds instead of unioning `READBACK`, so a declaration
names only what the source produces. `examples/vulkan-source` demonstrates
both GPU paths, and `examples/minimal-source` / `examples/vello-source` use
the CPU helper.

**What remains.** The web has no zero-copy transport (item 14's PNG path is
still a readback); a target handed to the presenter by the host (stage 2)
would remove the CPU helper's upload as well.

### 7. Linux presenter and capability negotiation — not started

**Goal.** Start with the portable readback path (RGBA frame →
`GdkMemoryTexture` → GTK snapshot), then Vulkan external memory, DMA-BUF,
EGL images, sync file descriptors and GSK/GTK renderer capability
detection. GTK and wgpu may not share a device or even a graphics API, so
the readback path stays.

**Today.** No Linux presenter crate exists, but the contract it will
consume does: the renderer interface (`Renderer`, `SourceCapabilities`,
`FrameKinds` in `nsh-render-core/src/source.rs`; see *Frame sources* in
`docs/architecture.md`) is what a Linux host crate registers against,
`FrameKinds::DMA_BUF` is already declared, and `nsh-render-wgpu` attaches
through `RuntimeSource` unchanged. The worker's asynchronous RGBA8
readback (`crates/nsh-render-wgpu/src/present/readback.rs`) is the portable path the
Linux presenter starts from, and the CPU-readback kind is the fallback
every source declares.

**Remaining.** Everything above, beginning with the readback presenter and
its capability detection — and the `Frame` variant for external memory
that the declared `DMA_BUF` kind waits on.

### 8. Render target capability protocol — partial

**Goal.** Negotiate output format, alpha mode, color space, HDR, sample
count, depth/stencil, render scale, maximum target size, transparent
background and readback support. Keep the split explicit: the scene owns
HDR targets, depth, MSAA, picking, shadow maps and post-processing;
`nsh-render-wgpu` owns the final single-sampled present target, its color space,
its alpha mode and the composition.

**Today.** The split exists in embryo. The host owns the final
single-sampled target and picks its format per platform, tags IOSurfaces
as sRGB (`crates/nsh-render-wgpu/src/present/iosurface.rs`) and enforces a maximum
target side; a `WgpuScene` owns its depth buffer, and a neutral `Scene`
gets one from `nsh-render-scene-wgpu`. The negotiation contract now
exists (`crates/nsh-render-wgpu/src/capabilities.rs`): the application states
`RenderOptions` (a sample count and, on Windows, an adapter LUID), the wgpu
backend maps them onto a `TargetPreference` (color space, alpha mode, sample
count) in `WgpuOptions::target`, and the domain resolves it once at creation into
the `TargetCapabilities` it actually grants — queryable as
`WgpuDeviceDomain::capabilities` and `WgpuContext::capabilities`, with
`target_format()` reading the granted format as the single source of
truth. The display half of the negotiation has its own declaration now:
a renderer states `SourceCapabilities` — the frame kinds it can
produce on this platform (`FrameKinds`), its preferred `PresentMode`,
the preferred representation's `FrameFormat` and the frames' `ColorSpace`
— the host asks before paying for a handoff, and CPU readback is always
declared (`crates/nsh-render-core/src/source.rs`);
`WgpuDeviceDomain::frame_capabilities` derives the wgpu backend's
declaration from the granted target capabilities. The granted format is
always the platform's presentation format,
and `copy_source` is always true as a capability; each pool requests
`COPY_SRC` only when it actually copies — the CPU-readback presenter does
every frame, the IOSurface and shared-texture presenters do not (they hand
the surface or the shared texture to the display side), and picking reads
the scene renderer's own on-demand id target, not this one. Capture
snapshots the window. The target pool, its resize rebuild and the
maximum-side quota read the granted capabilities. A preference the
platform cannot grant is downgraded with a spelled-out reason in a
stable order and reported once per worker as a `targetChanged` event
carrying the requested values, the granted capabilities and the
reasons — never silently substituted; an application that cannot render
under the granted capabilities fails its own `setup`, so no new fatal
error path exists for downgrades. The demo requests 4× MSAA, is granted
1× with the `msaa-not-implemented` reason and shows both in its status
line.

**Remaining.** The implementations behind the negotiation: HDR, MSAA,
transparent windows and alpha composition, and render scale are reported
as downgrades today rather than probed or granted. So is per-platform
capability detection (the D3D shared-texture format set, DMA-BUF
modifiers). The final target's `COPY_SRC` is now requested only by a
presenter that copies; the on-demand id target of item 9 is a separate
texture with its own usage.

### 9. Picking and asynchronous queries — partial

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

**Remaining.** Hover pick, box select, the normal/depth/UV buffers and
their asynchronous queries, and selection arbitration across several
viewports. The web runtime has no picking service (its pointer protocol
carries deltas, not positions). A delivered readback result and an applied
business update each mark the worker dirty, so both already draw a frame on
their own; if a scene ever needs to repaint without one — a persistent
hover highlight, say — an explicit repaint request can be introduced then.

### 10. A complete input model — partial

**Goal.** Pointer capture, left/middle/right buttons and their state,
modifiers, keyboard focus and keymap, trackpad pinch, touch, pen pressure
and tilt, multi-finger gestures, points-to-physical-pixels conversion, and
input tagged with the camera generation. Middle-drag pan, alt-orbit, box
select and gizmo dragging all depend on these.

**Today.** `RenderInput` (`crates/nsh-render-core/src/input.rs`) carries full
pointer transitions (phase, logical position and delta, the button a
transition belongs to and the held-button mask, modifiers, pointer id and
device, pressure and tilt), scroll with modifiers, a pinch gesture, key
transitions on a portable keymap, and focus and capture notifications;
positions are logical points and convert to physical pixels through
`WgpuContext::scale_factor`. `UpdateQueue` coalesces only adjacent moves
of one pointer with identical buttons, modifiers and device. The macOS
host (`crates/nsh-render-macos/src/view.rs`) forwards AppKit left, right,
middle and numbered button events with capture on down and release on up,
tracking-area enter/leave and moves, `flagsChanged` modifier transitions,
`keyDown`/`keyUp` mapped from the ANSI virtual key codes (text input and
IME deliberately excluded), the magnify gesture as pinch with its phases,
and pressure and tilt. It cancels every held button and the capture when
the window resigns key, the view is hidden or leaves its window, and
reports focus on the window's key-status changes. The demo orbits on
Alt+left drag (a plain left drag past the click threshold orbits too),
pans on middle drag, zooms on wheel and pinch, and selects on click. The
web viewport maps two-finger gestures and Ctrl+wheel pinch onto the same
scroll input (`examples/dcc-demo/App.tsx`).

**Remaining.** Text input and IME; touch and pen pointers and multi-finger
gestures (the pinch is forwarded, the rotation gesture is not); a portable
keymap beyond the ANSI codes and the other platforms' key mappings;
camera-generation tagging; and the interactions this model enables — box
select, hover pick and gizmo dragging.

## P2 — Developer experience and scale

### 11. Registration and declaration layer — partial

**Goal.** An app writes only a `Scene` (a `WgpuScene` for the escape
hatch) and its business props/events. This covers a registration macro, a TSX wrapper for
the viewport, shared `paused`/`renderScale`/`frameRate` props, shared
`onError`/`onFrameStats` events, generated TypeScript declarations, a
capture API and a reset/recovery API.

**Today.** `register_scene` plus `#[native_components(macos)]` registers a
scene factory as a native component (`crates/nsh-render-macos/src/host.rs`,
`examples/dcc-demo/native/src/lib.rs`). The `paused` prop is already
handled by the host rather than the scene, the host emits `error` and
`frameStats` for every scene, and `NSH_RENDER_CAPTURE` provides an
environment-variable capture.

**Remaining.** The shared TSX viewport wrapper (the demo declares
`nativeComponent` inline in `examples/dcc-demo/App.tsx`), the
`renderScale` prop, generated TypeScript declarations, a real capture API
and a reset/recovery API.

### 12. Resource loading and hot update — partial

**Goal.** Asynchronous mesh and texture upload, incremental document
revisions, shader hot reload, asynchronous pipeline compilation, caches
shared between viewports, GPU resource eviction, a memory budget, large
loads that never block the UI, and cancellation when a scene is destroyed.
Cache keys should name device generation, resource id and content revision.

**Today.** The domain-wide typed cache shared between viewports exists
(`WgpuContext::shared_resource` in `crates/nsh-render-wgpu/src/device/domain.rs`),
and resource creation already happens off the UI thread on scene workers.

**Remaining.** Everything else: asynchronous upload and pipeline
compilation, hot reload, eviction, the memory budget, cancellation, and
cache keys that carry generation and revision (today they are plain
strings).

### 13. Statistics, diagnostics and profiling — partial

**Goal.** CPU update time, encode time, GPU time, readback time, present
latency, frame-pool occupancy, target bytes, readback bytes, device
generation, presenter mode, adapter information, render scale and physical
size. The presenter mode must be visible — IOSurface, shared texture,
DMA-BUF or CPU readback — so a readback path is never mistaken for
zero-copy.

**Today.** `RenderStats` reports the frame counters (submitted, displayed,
coalesced, rendered and tick-skipped frames), the tick interval and the
measured frame rate, plus the facts that decide what those numbers mean:
the presenter mode (`presentMode`: IOSurface, shared texture, DMA-BUF or
CPU readback), the device generation, the target's physical size and
bytes, the target pool's slot count and in-flight slots, the bytes copied
to the CPU per frame (`readbackBytes`, 0 on the zero-copy path), and the
per-second update/encode/present/slot-cycle timings with their maxima. It
reaches the app as `frameStats` (`crates/nsh-render-core/src/stats.rs`,
`crates/nsh-render-core/src/protocol.rs`,
`crates/nsh-render-wgpu/src/worker/pacing.rs`), and the same window is logged by the
worker's pacing line. `deviceReady` reports the domain id, backend, adapter
name and generation.

**Remaining.** GPU time (timestamp queries), percentile and histogram
distributions, render scale (not implemented yet), per-pass or per-scene
breakdowns, and readback bytes for scene-side queries — only the
presenter's copy is counted today.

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

**Today.** Unit tests cover queue coalescing, overflow and ordering
(`crates/nsh-render-core/src/update.rs`), concurrent device and resource sharing
(`crates/nsh-render-wgpu/src/device/domain.rs`), IOSurface target allocation and
device-loss recovery, and — with an injected clock
(`crates/nsh-render-wgpu/src/clock.rs` and `worker/mod.rs`) — the frame clock: same-vsync
de-duplication, one-timestamp fan-out to two viewports, on-demand and
continuous rendering, the domain and per-viewport frame-rate caps,
invisible and zero-sized viewports, the stall valve, and `Wake` reaching
a hidden worker. `nsh-render-cpu` renders the neutral vocabulary into a
committed golden image (a 320x200 cube on a grid, per-pixel tolerance, with
a coverage check that a blank frame cannot pass), and
`crates/nsh-render-wgpu/tests/neutral_parity.rs` renders the same scene
through the real wgpu runtime and compares it with the software one within a
tolerance. The `NSH_RENDER_CAPTURE` path exercises the real wgpu/Metal
pipeline and AppKit composition for manual verification (see the README).

**Remaining.** The multi-viewport, DPI,
resize-storm, device-loss and long-run scenarios; and all performance
baselines.

## Out of scope

Scene graphs, glTF/FBX/USD import, a full PBR material library, BVH,
gizmos, undo/redo, animation, physics, a plugin system and any document
model belong to the DCC application or to separate render crates. The
framework owns scene lifetime, the device and resource context, input and
messages, frame scheduling, platform presentation, recovery and
diagnostics.

## Recommended order

1. Shared device domain (the multi-viewport resource model).
2. macOS IOSurface presenter (no per-frame CPU readback).
3. Display link, visibility and full lifecycle recovery.
4. Windows D3D12/D3D11 with DirectComposition (the second platform).
5. Picking, the full input model and target capability negotiation.
6. Linux readback and DMA-BUF.
7. The TSX/registration layer, diagnostics and long-run stability tests.
8. iOS and Android once the desktop model is settled.

## Where this leads

The platform half of P0 is in place: one device domain per surface, an
IOSurface presenter on macOS, a shared-texture presenter behind a
DirectComposition visual on Windows, a native frame clock and lifecycle
recovery. The backend-neutral scene vocabulary and its two implementations —
wgpu and a software rasteriser — are in place, and the demo draws through
them. The next step is not more rendering features but the P1 capability
layer — what a target can be asked for, picking, and the complete input
model — then the Linux presenter, with the automated verification of item 14
(resize and device-loss storms, long runs) growing alongside them. With those, `nsh-render` moves from a convincing technical demo to
infrastructure a real DCC viewport can be built on.
