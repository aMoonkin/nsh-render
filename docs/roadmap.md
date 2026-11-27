# Roadmap

This document is the forward plan for nsh-render: what the next three to
twelve months look like, in what order, and why. It replaces the numbered
ledger that lived here before. That ledger predates picking, the
frame-source seam and CI, and its remaining items are re-planned below from
the current state of `main`.

## The frame

Five settled points shape every item below.

1. The library has two roles, which share a presenter but not a contract.
   In the simple mode the application implements `Scene` and the framework
   draws; picking, materials and the draw list belong only to this mode.
   In the bring-your-own-renderer mode the application implements
   `FrameSource` and hands the host frames.
2. Zero-copy sharing plus a fence is the target transport on every
   platform: IOSurface on macOS, a shared NT handle on Windows, DMA-BUF on
   Linux. CPU readback is the fallback everywhere, stays visible in
   `frameStats`, and is never the default.
3. Two clock ownerships are supported and remain: `Driven`, where the host
   ticks the source, and `Pushing`, where the renderer owns its loop and
   leases frames. No engine is ever forced to be pumped.
4. Capability negotiation is the missing middle. `FrameKinds` declares the
   kinds a frame can have, and nothing negotiates. A source must declare
   what it can produce, a presenter must declare what it can show, and the
   pair must agree before the first frame.
5. Three asks belong upstream in NSH, listed under Blocked upstream: a TSX
   face for the render component, a per-view visibility callback, and a
   scale factor on the host's `Placement`.

## Where we are

The crates are versioned 0.1.0 and unpublished; the demo consumes them through
path dependencies. CI is `.github/workflows/ci.yml`:
`scripts/verify.sh --quick --portable` on Linux, and on `windows-latest` the
portable tests plus `cargo check --all-targets` on the Windows-facing crates.
Two pull requests are open and unmerged: #15 fixes a Linux clippy lint in the
demo, and #16 adds a macOS job on the self-hosted Mac mini.

macOS is the reference platform. The presenter shows IOSurface frames as
layer contents, with CPU readback as the fallback. Each viewport has its
own `CADisplayLink` and reads window occlusion ahead of the link.
`scripts/smoke-macos.sh` drives the demo and exits 2 if a viewport locks
up; `NSH_RENDER_FORCE_HIDDEN` exercises the visibility path and
`NSH_RENDER_CAPTURE` the capture path. The known gap is the coalescing
hand-off: `MacHost` delivers frames with `DispatchQueue::main().exec_sync`,
so a busy main queue stalls the render worker.

Windows presents D3D11 shared textures. The composed path over
DirectComposition is the default, the layered path stays behind
`NSH_RENDER_NO_COMPOSE`, the clock thread is paced on `DwmFlush`, and the
backend pins the adapter the host window runs on by its LUID. The composed
viewport is not rebuilt after device loss, and the adapter-mismatch
fallback has never run: the test machine has one GPU. Verification is the
`windows-latest` CI job plus hand runs of the demo with
`NSH_RENDER_FORCE_DEVICE_LOST` and `NSH_RENDER_CAPTURE`.

The web runtime keeps one WebGPU device per viewport and ships each frame
to the DOM as a PNG data URL. `scripts/smoke-web.sh` drives the demo in
headless Chrome over CDP. This platform has no worker threads and no
device recovery, and the scale factor is fixed at 1.0.

The CPU backend exists for tests: `crates/nsh-render-cpu/tests/golden.rs`
renders a 320x200 cube, and `neutral_parity.rs` and `pick_parity.rs` hold
the wgpu backend to it. The frame-source seam is proven without a GPU:
`crates/nsh-render-component/tests/frame_source.rs` drives a driven and a
pushing source through the component contract. Picking landed with draw
ids in the scene vocabulary, an id pass in each backend, and answers
dropped on device-generation change.

The gaps the README lists are unchanged. There is no Linux presenter:
`FrameKinds::DMA_BUF` is declared and no `Frame` variant carries one. The
seam has one real implementation, wgpu; the rest are test fixtures. The
vocabulary has no MSAA (the demo asks for 4x and is granted 1x with the
reason `msaa-not-implemented`), no textures, no blending, no multiple
passes and no custom shaders; `register_wgpu` with a `WgpuScene` is the
escape hatch. There is no published performance data.

## Milestone 1: Capability negotiation

Everything later in this plan hangs off negotiation: the Linux presenter
needs format and modifier agreement before it can import a buffer, and the
rendering features need a contract to state their requests in. Today
`SourceCapabilities::new` unions readback unconditionally, and
`TargetCapabilities::resolve` grants defaults with downgrade reasons.
Neither side has seen the other's declaration.

### 1. Negotiation before the first frame

Extend the capabilities exchange into a real protocol. A source declares
the kinds, formats, sizes and sample counts it can produce. A presenter
declares what it can show. Attach either settles on a mode both sides
accept or fails with a named error. Today a source offering only zero-copy
kinds and a presenter able to show only readback would pick
`FrameKinds::preferred` and produce frames the host cannot display.

Done when a contract test next to `frame_source.rs` drives exactly that
pair: the two agree on readback, `presentMode` reports it, and a pair
with no common kind fails attach with a named error instead of rendering
nothing. The test fails today because nothing compares the two
declarations. Size M; runs headless, no special hardware.

### 2. Grants for MSAA, render scale and transparent windows

The three dimensions the vocabulary carries but never grants become real.
The wgpu backend learns to grant sample counts above one. Render scale
propagates from the negotiated contract to the target size, so a viewport
on a 2x display renders at device pixels. The alpha arm resolves to a
transparent frame when the host window allows it, instead of the downgrade
reason `alpha-needs-a-transparent-host-window`.

Done when the demo's 4x request is granted and its status line shows no
`msaa-not-implemented`, when `neutral_parity` and `pick_parity` pass at
sample count 4, and when a capture shows a transparent viewport composited
over host content. Ordered after item 1 so the grants flow through the
negotiated contract rather than new ad-hoc fields. Size L; needs the macOS
and Windows GPU machines, plus a HiDPI display for the scale arm.

## Milestone 2: A Linux presenter

Linux is the only desktop platform without a presenter. `FrameKinds::DMA_BUF`
exists in the vocabulary and nothing produces or consumes one. The platform
comes up in the order the others did: readback first, zero-copy second.

### 1. A GTK presenter on the readback transport

A new crate presents CPU readback frames through a GTK 4 widget and
implements the seams the other presenters already have: attach, visibility,
the driven clock, resize and pointer input. The wgpu backend already runs
on Linux, so the work is the presenter and its host glue.

Done when the demo runs on a Linux desktop with `presentMode=readback`,
picking works through the same pointer path the other platforms use, and
`NSH_RENDER_CAPTURE` produces a frame capture. Comes first because it
brings up every platform seam on the transport that already exists
everywhere, leaving the next item to add only the new transport. Size M;
needs a Linux desktop with GTK 4.

### 2. DMA-BUF frames with fences

`docs/architecture.md` lists a `Frame` variant for Linux external memory as
outside version 1; this item adds it. The wgpu backend exports Vulkan
external memory, the presenter imports it as an EGL image, and acquire and
release travel as sync-file fences, giving the texture-pool handshake the
fence the zero-copy paths promise. What the presenter can import is decided
by the EGL stack and GSK, which is the presenter half of milestone 1's
negotiation, formats and modifiers included.

Done when the demo runs with `presentMode=dmaBuf`, `readbackBytes` stays
at zero, and a parity test renders the golden scene through both the
readback and DMA-BUF paths. Depends on milestone 1: without format and
modifier agreement there is no buffer layout both sides understand. Size L;
needs a Linux machine with a Vulkan GPU under Wayland.

## Milestone 3: The scene layer and the two roles

With the transport settled, this milestone grows the two roles. Picking,
materials and the draw list belong only to the simple mode; the
frame-source role grows by proving itself against a real engine.

### 1. Picking beyond the click

Picking today answers a click with a draw id. This item adds hover picking,
throttled so the id pass does not run on every move event; box select over
a dragged rectangle; asynchronous queries for normal, depth and texture
coordinates at a picked point; and arbitration that resolves a click
falling on two overlapping viewports to one selection.

Done when `pick_parity.rs` covers hover and box select with both backends
in agreement, the normal and depth answers match the CPU rasteriser within
tolerance, and the demo resolves an overlapping-viewport click to a single
selection. Size L; needs the GPU machines.

### 2. The input model, completed

The vocabulary carries pointer, scroll, pinch, key transitions, focus and
capture; text input and IME are not modelled, and the hosts forward
unevenly: macOS forwards keys through the portable keymap, Windows forwards
pointer and wheel only, the web host forwards pointer deltas and scroll.
This item models text and IME, brings the Windows and web hosts to parity,
and tags camera moves with the generation of the frame they came from, so
a late answer can be dropped the way pick answers already are.

Done when a key-driven camera move in the demo works the same on all three
platforms, a text field accepts composed IME text, and a test drops a
stale-generation pointer answer. Size L; needs the GUI machines.

### 3. The registration and TSX layer

A shared viewport wrapper owns attach, shutdown and recovery on behalf of the
application; a `renderScale` prop replaces the native-side scale handling; a
capture API reaches `NSH_RENDER_CAPTURE` from TSX; and generated TypeScript
declarations replace the hand-written ones in the demo's `App.tsx`. The
declarations half is blocked on the upstream TSX face: the demo hand-writes
its `nativeComponent<Props, Events>` declaration, and the export behind it is
a hand-written `Ts::function` in the `NATIVE_EXPORTS` table of `nsh-js`, which
an extension cannot add to.

Done when the demo stops hand-wiring its viewport lifecycle and a
TSX-driven capture produces a file. The native half can proceed without
upstream; the declarations cannot. Size M; needs a GUI machine for the
demo-side verification.

### 4. External-engine scope

One real engine integration that is not wgpu: a sample Vulkan or Metal
`FrameSource` that owns its loop on the `Pushing` clock and leases frames
through the texture pool. Today the seam has one real implementation and
the rest are test fixtures; a real engine is what finds the gaps the
fixtures cannot. How far this item goes is Decision 3 below.

Done when the sample runs as a second viewport in the demo, holds its lease
inside `TARGET_SLOTS`, and its `frameStats` show the transport negotiated
under milestone 1. Ordered here because it exercises the negotiation from
the source side. Size M for the sample, L for the supported kit; needs the
GPU machines.

## Milestone 4: Stability and evidence

The last milestone hardens what exists and produces the numbers the README
says are missing.

### 1. A non-blocking coalescing hand-off on macOS

`MacHost` delivers frames to the main queue with `exec_sync`, so a busy
main queue stalls the render worker. The hand-off becomes non-blocking and
coalesces to the newest frame when the main queue falls behind.

Done when a run with an artificially blocked main thread shows the render
workers keeping their tick rate in `tickInterval`, the coalesced count
rising, and no deadlock in `smoke-macos.sh`. Size S; needs the macOS GUI
machine.

### 2. Windows device-loss rebuild and the missing verification runs

The composed viewport learns to rebuild its D3D11 device after device loss,
closing the gap the README lists. The two scenarios the current hardware
cannot cover get their runs: adapter mismatch, where the host adapter
cannot be pinned and the path falls back to readback, and teardown under
load.

Done when `NSH_RENDER_FORCE_DEVICE_LOST` on the composed path ends with a
rebuilt device and uninterrupted frames in a capture, and a run on a
two-GPU machine exercises the mismatch fallback. Size S for the rebuild, M
with the verification runs; needs a Windows machine, with two GPUs for the
mismatch arm.

### 3. Resource loading and the memory budget

Resource upload moves off the render thread and becomes asynchronous,
changed assets hot-reload, and a budget with eviction keeps texture and
mesh memory bounded. Cache keys carry the generation and revision of what
they hold, so a recovered device never serves a stale resource.

Done when the demo loads a large scene without blocking first paint, an
edited texture appears in the running viewport, and `frameStats` reports
`targetBytes` and `poolSlots` against a stated budget. Size L; needs the
GPU machines.

### 4. Statistics that explain a frame

`frameStats` gains GPU timestamps for the encode and render passes,
percentiles next to the mean-and-max counters, the render scale, and the
readback bytes picking spends. The schema change is recorded in
`docs/architecture.md`, which owns the protocol description.

Done when the demo status line shows a percentile, the new keys appear in
a captured `frameStats` event, and `readbackBytes` is confirmed at zero on
every zero-copy path in CI. Size M; needs GPU timestamp support on the GPU
machines.

### 5. Automated verification

Resize and device-loss storms, multi-viewport and mixed-DPI runs,
long-running leak checks, and stored performance baselines the CI compares
against. Pull request #16 adds the self-hosted macOS job this builds on.

Done when the storm suite reproduces the known device-loss gap on `main`
and passes with item 2, the suite runs on all three desktop platforms in
CI, and the baselines are published in `docs/`. Ordered last because it
locks in what the earlier items fix. Size L; grows the CI fleet.

## Dependencies

The ordering constraints, collected.

- Milestone 1 item 2 needs milestone 1 item 1: grants flow through the
  negotiated contract.
- Milestone 2 item 2 needs milestone 1: DMA-BUF import requires format and
  modifier agreement.
- Milestone 2 item 2 needs milestone 2 item 1: the readback presenter
  brings up the platform seams.
- Milestone 3 item 4 exercises milestone 1 from the source side, and its
  size depends on Decision 3.
- Milestone 4 item 5 locks in milestone 4 items 1 and 2 and assumes the
  runner pull request #16 adds.
- Milestone 3 item 3 is blocked on the upstream TSX face for its
  declarations half.
- The Windows arm of milestone 1 item 2 and the mixed-DPI runs in milestone
  4 item 5 want the upstream placement scale.
- The Windows visibility accounting wants the upstream visibility callback.

## Blocked upstream

Three asks belong to NSH. Each is small upstream and unlocks visible
behaviour here.

A TSX face for the render component. The demo declares its viewport with
`nativeComponent<Props, Events>` in `App.tsx` because the export behind it is
a hand-written `Ts::function` in the `NATIVE_EXPORTS` table of `nsh-js`; an
extension can register components but cannot add an export to that table. A
first-class export would let a package ship the declaration, and it unblocks
the generated declarations of milestone 3 item 3.

A per-view visibility callback. The Windows `NativeComponent` trait has no
visibility callback and visibility is a domain-wide paint gate, so
nsh-render uses the time of the last `draw` as a proxy and ticks while any
viewport painted within the last 500 ms. A callback would let the Windows
clock stop driving viewports the compositor is not showing, and would
replace the proxy in the visibility accounting.

A scale factor on `Placement`. The composed placement carries matrix, size,
clip, radii and alpha, and no scale, so the Windows presenter reads the DPI
of the process's first visible window. That is wrong whenever viewports
span monitors. A scale on the placement unblocks per-monitor DPI on the
composed path.

## Decisions for the maintainer

Four forks set the shape of the work. Each answer is stated with what it
costs.

Publish 0.1.0 before or after a Linux presenter exists? Before gets the
crates versioned sooner and lets downstream pin; the cost is a 0.1.0 with
no Linux presenter, and the `Frame` enum gains a variant in milestone 2,
which breaks every exhaustive match in a downstream presenter. After gives
0.1.0 the three-platform story and the negotiated contract; the cost is
that the crates stay unpublished until milestone 2 lands, and every
consumer builds from git.

Does the frame-source seam stay in this repository or move upstream into
NSH? Staying keeps the seam evolving at this repository's cadence, beside
the presenters that consume it; the cost is that an NSH application wanting
a hosted renderer depends on this crate, and the upstream TSX face still
has to name a concrete contract. Moving makes the seam the platform's
rendering contract and shrinks this repository to backends and presenters;
the cost is coupling the seam to the NSH release cycle and an upstream
review round for every change.

How far does external-API support go? The answers price milestone 3 item 4.
Documentation and test fixtures only: the seam is specified and the
fixtures prove the clocks and leases, and the first real engine finds the
gaps they cannot. A maintained sample: one Vulkan or Metal integration
lives in this repository and runs in CI, at the cost of maintaining an
engine binding that is not the product. A supported kit: helpers for
external-memory export, fence import and adapter pinning ship as library
API, at the cost of a stable surface taken on before the first external
user exists.

Do rendering features come before or after the capability protocol? This
plan orders them after: MSAA, textures, blending and multiple passes state
their requests through the negotiated contract. Before would put MSAA in
the demo sooner; the cost is a second pass over every grant path when the
protocol lands, and downgrade reasons that fork from the single place they
flow through today. After keeps one negotiation path; the cost is that the
demo renders at sample count 1 until milestone 1 item 2 lands.

## Not planned

The boundaries of the previous roadmap stand, with additions from this
plan.

- No scene graph. `Scene` describes one frame at a time; hierarchy,
  instancing and transforms belong to the application.
- No importers. glTF, FBX and USD loading stays outside the library.
- No PBR material library. `Material` stays a base color with flat or
  Lambert shading; richer shading goes through `register_wgpu` or an
  external engine.
- No BVH, gizmos, undo/redo, animation, physics or plugin system.
- No document model. The library renders frames and does not own the
  application's data.
- No mobile targets until the desktop model settles. iOS and Android share
  the zero-copy ideas and add lifecycle constraints this plan does not
  price.
- No custom shaders in the neutral vocabulary. The wgpu registration stays
  the escape hatch.
- No input or business updates for a bare frame source. A `FrameSource`
  that is not a `Scene` keeps its own camera, as `docs/architecture.md`
  records.
- No per-view capability renegotiation after attach. A view that needs a
  different contract reattaches.
- No HDR or wide-gamut output unless the negotiation milestone promotes it.
- The web runtime is maintained at parity and gains no features beyond what
  the shared seams require.

## What success looks like

A user of the library implements `Scene`, or registers an engine of their
own as a `FrameSource`, and drops the viewport into an NSH application. On
macOS, Windows and Linux the viewport comes up on the zero-copy path with
a fence, falls back to readback when the platform or the driver demands
it, and says which in `frameStats`. Picking, input, render scale and DPI
behave the same on all three. When something is wrong, the statistics and
a capture explain it without a debugger.
