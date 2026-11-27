[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

A work-in-progress native rendering extension for [Native Shell](vendor/nsh).
It has two roles, and an application picks one: describe a frame with the
backend-neutral `Scene` vocabulary and let NSH render it, or bring your own
renderer and hand NSH frames through the `FrameSource` seam. Either way NSH
owns the native component, the render worker, the target pool, input transport
and presentation.

## Two ways to use it

| You have… | Implement | Register with |
|---|---|---|
| no renderer, or want the framework's | a `Scene`: what one frame draws | `register_component` |
| your own renderer (Vulkan, Metal, a custom engine) | a `FrameSource`: where frames come from | `register_source` |

Both need one dependency (`nsh-render`) and one registration call inside the app's
`#[native_components(...)]` function. The two contracts do not meet: a
`FrameSource` never mentions a scene, a draw id or a backend type, and the scene
vocabulary never mentions a device, a swap chain or a platform.

### Simple mode: describe a scene

`Scene` describes one frame — a clear color, one camera, one directional light,
triangle meshes with a flat or lambert material, and line segments — and the
framework renders it (wgpu on the native platforms, a software rasteriser in the
tests). Picking is part of the vocabulary: `frame.pick(request_id, position)`
records a pick, and the answer arrives in `Scene::picked` with the `DrawId` under
that position.

```rust
use nsh_render::prelude::*;

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

struct MyScene {
    cube: Mesh,
    grid: Lines,
    camera: [[f32; 4]; 4],
}

impl Scene for MyScene {
    fn update(&mut self, update: SceneUpdate) -> Result<(), RenderError> {
        // Props, commands, animation and input arrive here, in order.
        Ok(())
    }

    fn frame(&mut self, view: &View, frame: &mut Frame) -> Result<(), RenderError> {
        frame.clear([0.05, 0.05, 0.07, 1.0]);
        frame.set_camera(self.camera);
        frame.set_light([0.4, 0.8, 0.3], [1.0, 1.0, 1.0, 1.0], 0.2);
        frame.draw(
            &self.cube,
            &Material {
                base_color: [0.9, 0.45, 0.2, 1.0],
                shading: Shading::Lambert,
            },
            IDENTITY,
        );
        frame.draw_lines(&self.grid, [0.3, 0.3, 0.35, 1.0], IDENTITY);
        Ok(())
    }
}
```

```rust
let mut options = RenderOptions::default();
options.sample_count = 4; // a request: the backend may grant less
nsh_render::register_component(components, "app.viewport", options, MyScene::new);
```

`examples/dcc-demo` is this mode end to end.

### Bring your own renderer

A `FrameSource` produces `nsh_render::Frame` values for a view: CPU pixels on any
platform, an IOSurface on Apple platforms, a shared NT texture on Windows. The
host owns the view and the presenter; the source owns the device, the resources
and — unless it asks to be driven — its own loop.

```rust
use std::sync::Arc;

use nsh_render::{
    AttachedView, FrameClock, FrameSource, PhysicalSize, SourceCapabilities, SourceView,
    ViewBinding,
};

struct MyEngine; // your Vulkan/Metal/custom renderer

impl FrameSource for MyEngine {
    fn capabilities(&self) -> SourceCapabilities {
        // CPU frames everywhere; IOSURFACE or SHARED_TEXTURE where the
        // platform can present them.
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing // your renderer owns the loop
    }

    fn id(&self) -> u64 {
        1
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        // Start (or retarget) the engine's loop at this view. Each frame it:
        //   1. waits until the view is visible and non-empty,
        //   2. takes a lease with `binding.outlet.acquire()` (none: skip),
        //   3. renders into an image it owns,
        //   4. hands both to `binding.outlet.deliver(lease, frame)`.
        AttachedView {
            view: Arc::new(MyView),
            updates: None,
        }
    }
}

struct MyView;

impl SourceView for MyView {
    fn set_visible(&self, visible: bool) {}
    fn set_continuous(&self, continuous: bool) {}
    fn set_frame_rate(&self, rate: Option<u32>) {}
    fn set_scale_factor(&self, scale: f32) {}
    fn resize(&self, size: PhysicalSize) {}
    fn shutdown(&self) {}
}
```

```rust
nsh_render::register_source(components, "app.viewport", MyEngine::new());
```

- `FrameClock::Driven` means NSH ticks you (`tick(now, interval)`), which is what
  the built-in wgpu backend does. `Pushing` means the platform only reports
  visible or hidden, size and scale, and your loop produces when it has a frame.
- The lease is the backpressure: a pushing source never runs more than the pool's
  slots ahead of the presenter, and a hidden or zero-sized view receives no work.
- A bare frame source gets no business updates or input (`updates: None`) and no
  picking; those belong to the scene layer.
- Capabilities, leases and the release rule are the contract; the details are in
  `docs/architecture.md` ("Frame sources").

## Current vertical slice

- Backend-neutral `SceneUpdate`, native input, bounded update queue and frames.
- A backend-neutral scene vocabulary (`nsh_render_core::scene`): a `Scene`
  describes one frame as a draw list — meshes with flat or lambert
  materials, line segments, a camera, a light and a clear color — in plain
  arrays, never a rendering API. `nsh-render-cpu` is a deterministic
  software implementation of the same seam: one worker thread per view,
  depth-tested rasterisation into premultiplied RGBA8, and a committed
  golden-image test proving the vocabulary renders without a GPU backend.
  The same scene also runs on wgpu through `NeutralScene`. Its renderer,
  `nsh-render-scene-wgpu`, owns one pipeline per shading mode, a line
  pipeline, a depth buffer, the per-draw uniform slot and the mesh cache,
  takes only raw wgpu handles, and builds on wasm32 and Windows; the native
  worker and the web presenter share it. A test renders the scene on both
  backends and compares the pixels within a tolerance.
- Backend-neutral `RenderOptions` (requested sample count and adapter
  preference) that `register_component` turns into the backend's device
  options, so an application registers a viewport without naming a device
  domain; `register_component` takes a neutral `scene::Scene` and wraps it in
  `NeutralScene` internally. A scene with business events (a click selects an
  object) implements `SceneEvents` next to `Scene`. `register_wgpu` stays the
  backend-specific escape hatch for a custom `WgpuScene`. On
  Windows the wgpu backend defaults to D3D12 because the composition
  presenter opens the renderer's shared textures through its D3D11/D2D
  device; `WgpuOptions::backends` overrides that policy.
- A public frame-source contract below the scene layer, for
  bring-your-own-renderer integrations: a `FrameSource` produces `Frame`
  values for a view, declares its capabilities (the frame kinds it can
  produce, its preferred presentation, format and color space — CPU
  readback always available) and its clock mode — driven (the platform
  ticks it) or pushing (the renderer owns its loop and presents within
  the outlet's credits, so it never outruns the presenter). The platform
  hosts consume that contract and nothing above it; the wgpu backend
  crosses it through `RuntimeSource`, and `register_source` is the entry
  point for a bare source. See *Frame sources* in
  [docs/architecture.md](docs/architecture.md).
- An AppView-scoped `WgpuDeviceDomain`: lazy initialization on a scene worker,
  shared Device/Queue and a type-checked resource cache for pipelines, buffers
  and other application resources.
- A wgpu worker per view with ordered scene updates, three render/readback
  targets, backpressure and frame statistics.
- A declared coalescing contract: props and animated values coalesce by
  name (the latest write wins) while commands and input keep their order.
  A burst of drops from a full channel or update queue collapses into one
  error per overload episode, recovery emits `overloadRecovered` with the
  dropped count, and `reset()` clears pending updates and notifies the
  scene so the app can resend its state.
- A vsync-driven frame clock: each visible view arms an
  `NSView.displayLink` (macOS 14+), the device domain de-duplicates the
  callbacks of one vsync and fans one tick out to every visible worker.
  On-demand (the default) renders at most one frame per tick and only when
  dirty; continuous mode renders every tick. An invisible (hidden,
  minimized, occluded, off screen, zero-sized) viewport receives no ticks
  and does no work; a pointer update lands on screen within one vsync. A
  frame-rate cap is set per domain (`WgpuOptions::frame_rate`) and per
  viewport (the `frameRate` prop overrides it). If the clock ever stalls,
  a dirty worker renders anyway after about 50 ms, so a dead display link
  cannot wedge the viewport.
- macOS `NativeComponent` registration with full input forwarding: left,
  right, middle and numbered mouse buttons with their held state,
  modifiers, keyboard on the ANSI keymap (no text input), the trackpad
  pinch gesture, pointer enter/leave, capture, and a cancellation of every
  held button when the window loses key status — plus resize and DPI.
- Bounded device recovery: a lost device, a failed frame completion or a
  failing `setup`/`render` restarts the worker's device generation
  (`teardown` → backoff → fresh adapter/device → `setup` → rebuilt target
  pool) with exponential backoff and a terminal error after the attempts run
  out. The scene's CPU state survives, frames of a superseded generation are
  dropped at the presenter, and the app sees the cause as `error`, then
  `deviceReady` again and `deviceRecovered`.
- Metal targets render directly into retained, sRGB-tagged IOSurfaces shown as
  `CALayer.contents`; that path performs no per-frame CPU readback or pixel
  copy. Non-Metal/failed surface allocation falls back to asynchronous RGBA8
  readback into an sRGB `CGImage`.
- The final target's capabilities are negotiable and queryable: the app
  states a `TargetPreference`, the domain resolves it once into the
  `TargetCapabilities` it grants (`WgpuContext::capabilities`), and any gap
  is reported once per viewport as a `targetChanged` event with the
  requested values, the granted capabilities and the reasons — never a
  silent substitution. The demo requests 4× MSAA through `RenderOptions`
  (`sample_count`), which is not implemented, and its status line shows the
  granted 1×.
- `frameStats` carries the runtime facts: which presenter is live
  (`iosurface`, `sharedTexture`, `dmaBuf` or `readback`), the target's size
  and bytes, the target pool's occupancy, and per-second update, encode and
  present timings — so a fallback to CPU readback can never be mistaken for
  the zero-copy path.
- `examples/dcc-demo` in the standard NSH layout (a TSX app plus a
  `native/` Rust crate, detailed below): two viewports sharing one Metal
  device, pipeline and mesh buffers while keeping independent camera
  uniforms, depth and targets.

Linux, mobile and direct native backends are subsequent work. The Windows
presenter shares D3D12 textures with the window's D3D11 device and shows them
through a DirectComposition visual, so the frames reach the screen without a
CPU copy; CPU readback stays as the fallback. The crates are version 0.1: the
public Rust API only changes additively within a minor version, and any
breaking change is listed with a migration path. The TSX wire protocol (prop,
command and event names and their payloads) is a live contract and does not
change silently. The demo's
native click selection is a runtime pick: the scene records the click on
the next frame, the backend renders an id pass only for that frame and
reads the one texel back asynchronously — a real GPU pick, still without
ray casting or a BVH. The scene keeps its CPU ray test as the fallback the
web host uses.

The crate and module boundaries, the GPU lifetime rules and the wire
protocol are recorded in [docs/architecture.md](docs/architecture.md). The
engineering roadmap from this slice to a reliable render component is in
[docs/roadmap.md](docs/roadmap.md).

### Statistics

`frameStats` is the runtime truth, and its counters mean:

- `ticks` counts vsync ticks received; `rendered` the frames they produced;
  `skippedInvisible`/`skippedCapped`/`skippedBusy` the ticks that produced
  none, by reason.
- `submitted` and `rendered` advance together today (every rendered frame is
  submitted in the same turn); `displayed` counts hand-offs to the platform
  presenter, not frames the compositor painted — on Windows a newer frame may
  replace an undrawn one before the next paint.
- `coalesced` counts updates the update queue folded because a newer write to
  the same state superseded them.
- The `*_ms` timings are averages and worst cases over the same completed
  one-second window as the `pacing` log line and `effectiveRate`.

### Windows visibility

macOS reports each view's visibility, so a hidden or occluded viewport
receives no ticks and does no work. NSH's Windows host has no per-view
visibility callback, so the Windows clock is a **domain-wide paint gate**:
one clock thread per device domain ticks while any viewport of the domain
painted within the last 500 ms. A covered viewport of a painting domain can
still receive ticks; per-view visibility needs a host callback and is future
work.

## DCC example

The demo follows the standard NSH application layout.
`examples/dcc-demo/App.tsx` builds the workspace — header, two stacked
viewports, a right-hand property and display panel with buttons, and a
status bar — and declares the viewport with
`nativeComponent<Props, Events>("dcc.viewport", ...)`.
`examples/dcc-demo/native/` is the app's Rust crate, and its only render
dependency is the `nsh-render` facade. Its root `native/src/lib.rs`
declares `#[native_module("dcc-demo/native")]`, the app's UI set, which
registers the `WebHost` class the web build presents through (see below),
and `#[native_components(macos)]`, which calls
`nsh_render::register_component(components, "dcc.viewport", options,
|| scene::Scene::new(Picking::Runtime))` with backend-neutral
`RenderOptions` and the neutral scene; the facade builds the device domain
the views share and wraps the scene in `NeutralScene`. The facade is the one crate that pairs a backend
with a platform: the platform crates depend only on the `nsh-render-core`
contract, and the wgpu backend implements that contract, so neither knows
the other. `native/src/scene.rs` holds the scene both presentation paths
share: the cube and ground grid, the orbit camera, input handling, the
picking mode and the frame's draw list. It owns no GPU resources and has no
shader; the adapter's `SceneEvents` implementation forwards the events the
scene queues. The names the TSX side and the scene share (props, commands,
events) live in `native/src/protocol.rs`. `native/src/hosts/web.rs` renders
the same scene through `WebRenderHost::render_scene`; the native path needs
no app host module, because the facade's registration drives the neutral
scene directly. The native viewports pick through the runtime
(`Picking::Runtime`): the scene records the click with `Frame::pick`, the
backend renders an id pass for that frame and reads one texel back, and
`Scene::picked` maps the `DrawId` to the cube. The web host uses the
scene's CPU ray fallback (`Picking::Local`), because its pointer protocol
carries deltas rather than positions; `NSH_RENDER_PICK_AT` also exercises
that fallback.

The two halves speak the native-component protocol. The `turntable`,
`paused`, `frameRate` and `shading` props arrive as `SceneUpdate::Prop`;
`paused` also stops the view's continuous redraw, so a paused viewport
presents only the frames its updates cause, and `frameRate` caps this
viewport's frame rate (overriding the domain's `WgpuOptions::frame_rate`
fallback). `ref.command("resetCamera")` arrives as `SceneUpdate::Command`.
Pointer and wheel input arrive as `SceneUpdate::Input` without a JavaScript
round trip. The scene queues `selectionChanged` and `cameraChange`; the
adapter drains them through the host's sink. Results go back with `cx.emit`:
`deviceReady` (domain id,
backend and device generation), `deviceRecovered` (generation, attempts
and cause, after a restart), `overloadRecovered` (how many updates an
overload episode dropped), `selectionChanged`, `cameraChange`,
`frameStats` (submitted/displayed/coalesced/rendered frames, received
ticks and the per-skip-reason counters, the tick interval and the measured
effective rate — the status line shows the rate) and `error`. Pixels never
pass through JavaScript; the presenter shows them. In the demo log both
viewports report the same device domain id and the Metal backend, and both
log "render target presentation: IOSurface (BGRA8Unorm)".

## Frame clock and visibility (macOS)

Each visible viewport arms one `NSView.displayLink` (macOS 14 or later is
required) and the shared device domain is the single logical clock: the
domain de-duplicates the link callbacks that belong to the same vsync —
every view on a display fires its own — and fans one tick, with one
timestamp, out to every visible worker. Between ticks a worker blocks on
its channel instead of polling, so an idle on-demand viewport costs no
wakeups and an invisible one (hidden, minimized, fully occluded, off
screen, in a hidden app, or zero-sized) receives no ticks and does no
rendering or GPU work at all; the first tick after it shows renders again.
On-demand (the default) renders at most one frame per tick and only when
dirty; `paused: false` runs continuous mode, which renders every tick.
Pointer input marks the worker dirty and the following tick draws it, so
input is answered within one vsync — not within the frame already being
shown. A tick whose frame finds every target slot still held by the
display side is not dropped: the render stays pending and is retried on
the completion poll's cadence (4 ms), so a slot freed mid-vsync is used
at once and only a newer tick supersedes it. Once a second, each active
worker logs a `pacing` line at `-v`: the counters' deltas, which slot
state blocked the busy ticks and the average and worst-case time of each
phase from tick to reusable slot.

Two levels of frame-rate cap exist: `WgpuOptions::frame_rate` is the
domain-level fallback, and a viewport's `frameRate` prop overrides it. The
domain asks AppKit for the highest rate among the visible viewports, and a
worker also skips a tick that arrives sooner than its own cap. Skips are
counted in `frameStats` (`skippedInvisible`, `skippedCapped`,
`skippedBusy`, alongside `ticks`, `rendered`, the tick interval and the
measured `effectiveRate`). A lost or replaced device reaches even a hidden
worker at once through a wake message, so device recovery keeps working
while hidden.

## Web MVP: WebGPU in WebAssembly

NSH's web runtime has no native components, so
`nativeComponent("dcc.viewport")` stays an empty box there. The web MVP
presents the same scene through NSH's `<Image>` instead.
`native/src/hosts/web.rs` registers a `WebHost` class in the app's UI set;
the class renders one offscreen frame per call with wgpu's WebGPU backend
(`crates/nsh-render-web`), reads it back into RGBA8 pixels and answers a
`data:image/png;base64,` URL.
`App.tsx` keeps one instance per viewport and, once per animation frame while
the turntable runs (or when input, layout or prop changes make the scene
dirty), awaits `render(width, height, time)` and sets the answer as the
image's `src`. The image view keeps showing the last decoded frame until the
next one has decoded, so the presentation does not blank between frames. The
scene is the shared `native/src/scene.rs`, and the web presenter draws it
with the same `SceneRenderer` as the native worker, so geometry, camera and
shading modes match the native path.

This is the WebGPU-in-WebAssembly variant; the CPU rasterizer fallback was
not needed. Headless Chrome on the development machine provides a real
Metal-backed WebGPU adapter.

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

Prerequisites: the `wasm32-unknown-unknown` rust target, the `llvm-tools`
rustup component (it provides the `llvm-ar` above; recent Apple clang already
compiles C to wasm32) and `wasm-bindgen-cli` matching the runtime's recorded
version (`cargo install wasm-bindgen-cli --version 0.2.130` today). The AR/CC
overrides point the CLI at that archiver and a wasm-capable clang. The
command builds the web runtime (wasm-bindgen included), serves the app and
prints its address; open it in a browser with WebGPU.

What is real: WebGPU rendering of the same cube and grid, material and
normal color modes, orbit by drag, wheel zoom and two-finger pinch zoom
(the viewport's `onWheel` zooms on a mouse wheel or touchpad scroll; browsers
other than Safari report a touchpad pinch as Ctrl + wheel, which arrives
with `modifiers.control` set and zooms the same way), the panel buttons
(reset camera, pause/resume turntable, color mode), click selection and the
live status line (camera, frame count, render size, measured frame rate).

What is limited: each viewport owns its WebGPU device (no shared device
domain); every frame crosses as a PNG data URL, so the frame rate is lower
than the IOSurface path — about 53 fps per viewport at 924×313 on the
development machine; and WebGPU is required — without it the class rejects
with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` and the status line shows the
error.

### Opening the demo from another machine

WebGPU requires a secure context, and browsers do not treat
`http://<the-machine's-LAN-IP>:8791/` as one, unlike the loopback
`http://127.0.0.1:8791/`. Opened at the LAN address the page loads, but
the viewports stay empty and the status line reports
`Render error · ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: no WebGPU adapter: …
webgpu found no adapters`. Browsers without WebGPU, or a platform with no
GPU adapter at all, show the same error.

Two ways to reach the demo from another machine:

- Put an HTTPS endpoint in front of the dev server. A self-signed
  certificate is enough: the browser warns once, and after the warning is
  accepted WebGPU works. The reverse proxy can be any implementation; it
  must forward to `http://127.0.0.1:<the dev server's port>` and pass the
  WebSocket upgrade the development session uses, otherwise the page never
  connects.
- Tunnel to the dev server's loopback port over SSH:

  ```sh
  ssh -N -L 18791:127.0.0.1:8791 user@host
  ```

  then open `http://127.0.0.1:18791/`. Loopback is a secure context, so no
  certificate is involved.

## Run

The workspace uses the `vendor/nsh` submodule and its pinned Rust 1.98.1
toolchain. With the `nsh` CLI on your PATH:

```sh
nsh run examples/dcc-demo
```

or through the vendored CLI directly:

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

Alt+drag (or plain-drag) in the viewport to orbit, middle-drag to pan, use
the wheel or a trackpad pinch to zoom, click the cube to select it, and use
the NSH panel to reset the camera, pause the turntable or switch
material/normal colors.

## Test

```sh
scripts/verify.sh          # the full local matrix; exits non-zero on failure
scripts/verify.sh --quick  # host-only: fmt, clippy, tests, docs
```

`scripts/verify.sh` runs formatting, clippy with `-D warnings`, the workspace
tests, documentation, the demo host check, the Windows and wasm cross-checks,
the demo's wasm check and the dependency-direction check (including that
`nsh-render-cpu` depends on the contract and not on `nsh-render-wgpu`).
Every step logs under `target/verify/`. The software backend's golden test
compares its pixels with
`crates/nsh-render-cpu/tests/golden/cube_on_grid_320x200.png` within a
tolerance; regenerate it only after an intentional rendering change with
`NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden`.

On a machine with an unlocked GUI session, `scripts/smoke-macos.sh` launches
the demo host through a temporary `.app` and captures the window to
`target/verify/smoke-macos.png`; it reports SKIP (exit 2) when the screen is
locked.

To exercise the real AppKit renderer and capture the window through the same
`cacheDisplayInRect:` mechanism used by NSH's native tests:

```sh
mkdir -p "$PWD/target"
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

The capture is written after the 8th presented frame
(`NSH_RENDER_CAPTURE_AFTER=<serial>` delays it, so a run can capture a
settled or recovered viewport instead of the startup frames). It exercises
the real wgpu/Metal pipeline and AppKit composition, unlike a headless
screenshot.

Two diagnostic switches exercise device recovery in a real run (both are off
by default; the worker reads them once at spawn):

```sh
# Destroy the device right after frame 30 is submitted; the log then shows
# the ERR_NSH_RENDER_DEVICE_LOST error, a second deviceReady with the new
# generation, and deviceRecovered — and the viewport keeps drawing.
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo

# Fail the worker's second setup call (the first recovery retry) once.
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo
```

A third switch (macOS only, off by default) exercises visibility
scheduling:

```sh
# Every 180 ticks the viewport reports itself hidden for 180 ticks and
# visible again: the log shows the flips, the frame counters freeze while
# hidden (so does the CPU), and rendering resumes on its own. With the
# `,destroy` suffix the device is also destroyed at the first hide, and
# the hidden worker still recovers — the log shows deviceRecovered while
# no frames are drawn. The count advances with fired link ticks, so the
# window must be showing (a minimized, covered or locked screen fires
# none).
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo
```

A fourth switch exercises click picking without an actual click, for
unattended verification:

```sh
# Runs the scene's local CPU ray pick at the normalized position (0.5,
# 0.45) on the first recorded frame and logs the id
# (`NSH_RENDER_PICK_AT picked id 1 at [x, y] ...` — 1 is the cube, 0 empty
# space). This is the scene-level fallback, independent of runtime picking.
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo
```
