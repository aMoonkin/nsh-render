<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/nsh-render-mark-dark.webp">
    <source media="(prefers-color-scheme: light)" srcset="docs/brand/nsh-render-mark-light.webp">
    <img width="96" height="96" alt="nsh-render" src="docs/brand/nsh-render-mark-light.webp">
  </picture>
</p>

<h1 align="center">nsh-render</h1>

<p align="center">
  <a href="README.md">English</a> | <a href="README.zh-CN.md">简体中文</a>
</p>

A render viewport for [Native Shell](https://github.com/longbridge/nsh)
applications. Register a renderer you already own as a `Renderer` and hand NSH
its frames, or describe a frame with the built-in `Scene` vocabulary and the
framework draws it. Both run on the same host: NSH owns the native view, the
render worker, the frame targets, input and presentation.

Three properties follow from that split, and each one is a reading rather than a
promise:

- **Zero-copy.** A finished frame reaches the screen as an IOSurface on Apple
  platforms (macOS and iOS) and as a shared D3D12 texture on Windows; the presenter composites
  it without a pixel reaching the CPU. `frameStats` reports the path a frame
  actually took — `presentMode`, and `readbackBytes`, which stays 0 on both. A
  CPU renderer is not hidden by that number: the framework writes its pixels
  once into the same kind of surface and the frame reports `upload`.
- **One interface across platforms.** The same `Renderer` implementation, the
  same `components!` body and the same TSX mount a viewport on macOS, Windows,
  Linux, iOS and the web. Platform code lives in the host crates: an
  application names no `nsh-platform-*` crate and carries no `cfg` for the
  targets.
- **Working out of the box.** `nsh run examples/dcc-demo` opens a working
  viewport: the scene vocabulary supplies the camera, the lights, the meshes,
  picking and the frame loop, so there is no device, swap chain or present path
  to write. `examples/minimal-source` is the smallest complete application, one
  Rust file and one TSX file, and it is the same code on every platform.

![Live multi-backend render showcase: external Vulkan engine (0 B copy IOSurface), vello_cpu 2D vector source (1x upload), built-in 4x MSAA instanced 3D scene, and on-demand R32Uint Object ID + Rgba8Unorm Surface Normal GPU picking buffers.](docs/images/showcase.png)

<table>
  <tr>
    <td width="33%">
      <img src="docs/images/macos.png" alt="dcc-demo on macOS: two stacked viewports sharing one device domain over IOSurface, with live present statistics." />
      <br /><sub><b>macOS (dcc-demo)</b> — two viewports on one shared <code>WgpuDeviceDomain</code> over <code>IOSurface</code></sub>
    </td>
    <td width="33%">
      <img src="docs/images/windows.png" alt="dcc-demo on Windows: two stacked viewports sharing one DX12 device domain over DirectComposition shared textures, with live present statistics." />
      <br /><sub><b>Windows (dcc-demo)</b> — two viewports on one shared DX12 <code>WgpuDeviceDomain</code> over DirectComposition shared textures</sub>
    </td>
    <td width="33%">
      <img src="docs/images/web.png" alt="dcc-demo in Chrome: two live WebGPU canvases presenting zero-copy, with live present statistics." />
      <br /><sub><b>Web (dcc-demo)</b> — two live WebGPU canvases via NSH 0.9 <code>web.host</code>, <code>readback 0 B</code>, 4× MSAA</sub>
    </td>
  </tr>
</table>

## Architecture at a glance

![nsh-render architecture diagram showing BYOR Renderer and Built-in Scene entry points feeding nsh-render-core zero-copy bridge contract into macOS CALayer, Windows DirectComposition, and Web presenters.](docs/images/architecture.svg)

## Bring your own renderer (`Renderer`)

A `Renderer` produces `Frame` values for a view: an IOSurface (`Frame::Surface`)
on Apple platforms, a shared D3D12 texture (`Frame::Shared`) on Windows, a
Vulkan-exported DMA-BUF (`Frame::DmaBuf`) or portable CPU pixels
(`Frame::Readback`) on Linux's GTK presenter, and CPU pixels on the web. A CPU
renderer goes through the framework's one upload —
`nsh_render::cpu::surface`, `cpu::shared` on Windows, or `cpu::frame` on Linux —
so its frames present the same way as a GPU engine's.

The host can also own the target (stage 2). When a presenter attaches a pool,
`ViewBinding::targets` hands the source an `AcquiredTarget` to render into
directly — an IOSurface, a shared D3D12 texture, Linux DMA-BUF planes, mapped
CPU pixels, or the web `TargetHandle::WebCanvas` surface — and the source
submits a `TargetCompletion` instead of a `Frame`. On Windows the pool backs a
generation with shared D3D12 textures for a GPU source, or with pre-allocated
RGBA8 CPU slots for a CPU source (the host adopts the slot with one
`UpdateSubresource`). On Linux, `LinuxTargetPool` backs CPU sources with
RGBA8 `CpuPixels` slots and DMA-BUF-capable GPU sources with
`TargetHandle::DmaBuf` slots allocated through dynamically loaded `libgbm.so.1`
on a DRM render node (display-advertised modifiers with linear fallback) or
through linear `/dev/udmabuf`, accepting `TargetSync::Ready` or
`TargetSync::SyncFd`. On the web, an `nsh.json` `web.host` registers the
`nsh-render.surface` component (NSH 0.9 `player.registerComponent`) and
`WebTargetPool` presents a GPU source through that host-owned `<canvas>` on the
shared `GPUDevice` (`PresentMode::WebGpuCanvas`, 4× MSAA resolve,
`readbackBytes` 0), or a CPU source with one `putImageData`
(`PresentMode::Upload`); without a `web.host` the presenter keeps the stage 1
`<Image>` + PNG `Blob` URL fallback. `examples/minimal-source` and
`examples/vello-source` use the CPU slot; `examples/vulkan-source` imports the
host's IOSurface (macOS), shared D3D12 texture (Windows) or DMA-BUF (Linux)
into its own Vulkan device, and on Linux also exports a DMA-BUF as
`Frame::DmaBuf`; and all three fall back to the `Frame` path when a host offers
no pool. `examples/dcc-demo` mounts one unified `<Viewport>` across macOS,
Windows and the web.

The host owns the view and the presenter; the source owns the device, its
resources and, unless it asks to be driven, its loop. Registration is
`register_renderer` inside one `components!` body:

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

The crate's one `#[native_module]` also calls the web entry the macro stamps, so
the same registration reaches the page:

```rust
#[native_module("app/native")]
fn native(registry: &mut Registry) {
    __nsh_render_components_web(registry);
}
```

On the web, TSX mounts the registered source through the `RenderHost` class.
With an `nsh.json` `web.host`, the page's `web-host.js` supplies a host-owned
`<canvas>` that a GPU source presents into zero-copy and a CPU source fills with
one `putImageData`; without one, frames go through the stage 1 `<Image>` + PNG
`Blob` URL path. On macOS and Windows the generated hosts attach the source to
the native view.

### The loop and backpressure

The loop lives inside the engine. It takes a lease from the `FrameOutlet` before
it produces a frame and delivers when the frame is ready:

```rust
let Some(lease) = outlet.acquire() else { continue }; // backpressure
let pixels = engine.render(size);
// A CPU engine uses the framework's one upload; a GPU engine hands over its
// own Frame::Surface (macOS), Frame::Shared over its TexturePool (Windows),
// or Frame::DmaBuf on Linux (falling back to Frame::Readback).
let frame = nsh_render::cpu::shared(size, &pixels)?; // macOS: cpu::surface; Linux: cpu::frame
outlet.deliver(lease, frame);
```

A native build has one frame representation per presenter target. On Apple
and Windows `Frame::Readback` exists under the test-only `readback-frames`
feature and a GPU source that cannot export reports an error instead of
quietly reading the frame back; on Linux `Frame::DmaBuf` is the preferred
zero-copy frame when Vulkan can export it, and `Frame::Readback` is the
portable fallback (reported as `readback`, or `upload` for a CPU source).

### The contract in detail

- **Small.** Six methods across two traits (three on `Renderer`, three on
  `SourceView`), two structs and one registration. No serial, no generation, no
  id, no platform cfg. `set_visible`, `resize` and `shutdown` are required
  because they gate production; `id`, loop refinements (`set_continuous`,
  `set_frame_rate`, `set_scale_factor`, `set_render_scale`) and non-destructive
  control hooks (`request_frame`, `reset`, `recover`) all have safe defaults.
  `examples/minimal-source` runs this shape end to end against a CPU gradient
  on macOS, Windows and the web.
- **Past a fixture.** `examples/vello-source` rasterises a vector scene on the
  CPU with `vello_cpu`. `examples/vulkan-source` brings a real Vulkan device
  (its own instance, pipeline and offscreen image) and delivers frames from its
  own loop: on macOS it renders into an `IOSurface` imported through
  `VK_EXT_metal_objects` and hands the host a Metal-backed `Frame::Surface`; on
  Windows it exports its image as a shared D3D12 resource and delivers
  `Frame::Shared` with its own `TexturePool`; on Linux it exports a Vulkan
  image through `VK_EXT_external_memory_dma_buf` /
  `VK_KHR_external_memory_fd`, choosing display-advertised DRM modifiers
  with a linear fallback (and attaching an explicit `SYNC_FD` when
  supported), and delivers `Frame::DmaBuf` with slot release/presentation
  hooks. Either way the compositor shows the frame with
  no CPU copy, and the device stays the application's. When the host attaches
  a stage 2 pool it renders into the host's target instead — an
  `IOSurface` on macOS, a shared D3D12 texture ordered by a timeline semaphore
  on Windows, or DMA-BUF planes imported into its own Vulkan image memory with
  explicit modifier layouts and sync-fd submission when supported on Linux —
  and keeps the same zero-copy shape.
- **Two clocks.** `FrameClock::Driven` means the host calls
  `tick(now, interval)` and the source draws then; the wgpu backend works this
  way.
  `Pushing` means the source keeps its own loop: it takes a lease before
  producing a frame and delivers when the frame is ready, so it never runs more
  than the pool's slots ahead of the presenter. Hidden and zero-sized views
  receive no work.
- **Frames carry no identity.** The outlet stamps every delivery with the view's
  serial and with the generation last reported through
  `FrameOutlet::set_generation` — only a renderer that rebuilds its device
  reports one, at the rebuild. A source never numbers its own frames, and a
  frame from a superseded device generation never reaches the presenter.
- **Updates and picking stay separate.** The update channel is open to any
  source: `AttachedView::new(view).with_updates(sink)` receives the view's
  props, commands and input in order, the same stream the scene vocabulary's
  scenes receive; `new(view)` alone has the host drop them. Picking is the
  source's own. The contract's `Pick` and `DrawId` belong to the scene
  vocabulary. The two contracts never meet: a `Renderer` sees no scene, draw id
  or backend type, and the scene vocabulary names no device or platform.

## Describe a scene (`Scene`)

A scene receives ordered updates (props, commands, animation and input) and,
once per frame, describes what to draw: a clear color, one camera, one
directional light, triangle meshes (single draws or `Frame::draw_instanced`)
with a flat or lambert material, and line segments. `Frame::draw` returns a
`DrawId`; `Frame::pick`, `Frame::pick_hover`, `Frame::pick_box` and
`Frame::pick_query` (optional on-demand depth, normal and UV buffers) record
asynchronous picks whose answers arrive in `Scene::picked`.

```rust
use nsh_render::prelude::*;
use nsh_render::scene::Frame; // the draw list, not the presenter's frame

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
    fn update(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
        // Props, commands, animation and input.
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

Implement `Scene`, then register it across macOS, Windows, Linux, iOS and the
web with one `components!` body at the crate's root:

```rust
nsh_render::components!(fn register(components: &nsh_render::Components) {
    let mut options = RenderOptions::default();
    options.sample_count = 4; // granted when the adapter supports it; otherwise downgraded explicitly

    nsh_render::register_scene(components, "app.viewport", options, MyScene::new);
});
```

The macro stamps the four per-platform `#[native_components(...)]` entries
(Linux, macOS, iOS and Windows) the generated hosts call and a web entry the
crate's `#[native_module]` calls;
the
application names no `nsh-platform-*` crate and imports nothing extra
(`nsh-core` is already its dependency for `#[native_module]`). On the web,
`register_scene` wraps the scene in a lazily initialized WebGPU runtime, so one
un-`cfg`'d registration compiles on every target.

### Mounting it from TSX

The TSX side declares the viewport with
`renderComponent("app.viewport", { props, events })` from
`ts/render-component.ts`. That helper merges the host's three props (`paused`,
`frameRate`, `renderScale`), seven events (`deviceReady`, `deviceRecovered`,
`overloadRecovered`, `targetChanged`, `frameStats`, `captureReady`, `error`)
and three typed host commands (`reset`, `recover`, `capture`) — generated from
and verified against `nsh-render-core/src/protocol.rs` so Rust and TypeScript
never drift. `examples/dcc-demo` uses this mode end to end; `scripts/check-apps.sh`
type-checks and bundles all four examples with the NSH CLI.

A bring-your-own-renderer viewport mounts on the web too. Pass `module`, the app
set's specifier, and import that set once for its side effect, so a packaged
build keeps it. On the web the helper resolves the set's `RenderHost` class and
presents it into the page's host-owned canvas when `web.host` is configured
(otherwise the stage 1 `<Image>` PNG path); on macOS and Windows the `module`
and the import are inert. `examples/minimal-source` is the runnable form:

```tsx
import "minimal-source/native";

const Viewport = renderComponent("app.viewport", {
  module: "minimal-source/native",
});
```

## How it compares

![Measured integration and rendering performance: 0.06 ms external Vulkan handoff with 0 B copied vs egui/Qt/Slint, 0 occluded frames vs Electron/Slint, and Phase 1 built-in Scene speedup from 8-20 us/draw to 0.1-0.2 us/draw.](docs/images/benchmark.svg)

Six stacks drew the same scene under one contract: this crate, egui, Qt Quick,
Slint, Tauri and Electron ([nsh-bench](https://github.com/aMoonkin/nsh-bench)
holds the harness, the adapters and their runs). Two questions decided the
ordering, and neither is frames per second.

### 1. Who owns the frame

A frame this crate presents comes from a renderer the application owns: its own
instance, its own loop, its own memory, handed over as an IOSurface on macOS or
a shared D3D12 texture on Windows.

- **Electron** cannot take that frame: it belongs to Chromium's GPU process, so
  a native renderer enters only through offscreen rendering plus a compositor
  the application writes, and Chromium copies the canvas internally first.
- **Tauri** has no offscreen path at all: the renderer draws in the window and a
  transparent webview sits over it. The two layers do composite correctly, but
  focus splits between them.

### 2. What the boundary costs

Handed a frame from a foreign Vulkan device in a separate process on macOS, as
`examples/vulkan-source` does:

| Integration | Copied per frame | Copies | Adapter work (median) |
| --- | ---: | --- | ---: |
| `Frame::Surface` into the layer's contents (this crate) | 0 | 0 | 0.06 ms |
| egui: IOSurface imported as a Metal texture through wgpu's HAL | 0 | 0 | 0.47 ms |
| Qt Quick: IOSurface to a CPU image, then an RHI upload | 3.7 MB | down and up | 1.09 ms |
| Slint: IOSurface to a CPU image, then a GL upload | 3.7 MB | down and up | 2.56 ms |

Inside one device all four are zero-copy and within about 3x of each other per
draw (146–151 ns for the wgpu stacks, 428–486 ns for Slint and Qt), so cost
parity holds once the frame is already there. What differs is the price of a
frame that starts outside the framework's device: two stacks take it without a
copy, two pay for it every frame.

### 3. What compositing gives back

The frame is a layer, so the system applies placement, rounded clipping, opacity
and transforms without redrawing, and a covered viewport stops presenting:
measured 0 frames while occluded, against 77 for Slint and 76 for Electron with
their loops still running. The composition run also found Qt's rounded clip
rectangular, and showed that a Tauri webview does tint native content — focus,
not blending, is what splits there.

### 4. Where the benchmark found bottlenecks (and what Phase 1 fixed)

In the published six-stack run, the starter scene vocabulary cost 8–20 µs per
draw against 146–151 ns for the direct wgpu stacks because it hashed meshes on
every draw and issued one unbatched uniform bind per draw (1,024 cubes at 60 Hz
pushing, 56 driven, against egui's 90,109). Phase 1 subsequently replaced that
path with `Mesh::id()` caching, flat 96-byte storage records, contiguous
instanced batching, non-blocking macOS mailbox hand-off and direct completion
wakes (`crates/nsh-render-wgpu/tests/bench_regression.rs` now records 10,000
same-mesh draws in one instanced call at ~0.1–0.2 µs per draw on macOS; the
cross-stack report keeps the original pre-Phase-1 run until `nsh-bench` is
re-measured across all six stacks).

The method, the per-stack composition matrix, the latency figures and the
threats to validity are in [the
report](docs/design/render-integration-benchmark-results.md); the harness and
every run are in [nsh-bench](https://github.com/aMoonkin/nsh-bench).

## Platforms

- **macOS.** The wgpu backend renders with Metal into retained IOSurfaces (SDR
  BGRA8 or HDR `Rgba16Float`, with optional 4× MSAA resolve and premultiplied
  alpha) handed to `CALayer.contents` through a non-blocking coalescing
  mailbox. Each view has its own `CADisplayLink` with visibility scheduling,
  pause-when-clean clocking and frame-rate caps. A target that cannot be an
  IOSurface is an error; a CPU source's pixels are uploaded by the framework
  (`upload`).
- **iOS.** The presenter (`crates/nsh-render-ios`) shares the Apple IOSurface
  core (`crates/nsh-render-apple`: Stage 2 `AppleTargetPool`, coalescing
  mailbox, CPU upload and capture) with macOS, presenting IOSurfaces through a
  UIKit `UIView`'s `CALayer.contents`. A `CADisplayLink` clock follows the
  display's ProMotion rate, pauses when clean and immediately pauses and
  reports the viewport hidden on resign-active/background notifications. Direct
  touches, Apple Pencil pressure/tilt, pinch and pointer hover gestures,
  indirect scroll and hardware `UIKey` presses map to the portable input
  model; the crate is cross-checked for the iOS simulator and device targets
  and its pure mapping is unit-tested on the host. A target that cannot be an
  IOSurface is an error; CPU sources upload through `cpu::surface`.
- **Windows.** The wgpu backend renders with D3D12 into shared textures (SDR or
  HDR `R16G16B16A16_FLOAT` scRGB, with 4× MSAA resolve and premultiplied alpha)
  composited through a DirectComposition visual with bounded device-loss
  recovery. A paint-gated clock paces the worker. A GPU target that cannot be a
  shared texture is an error; a stage 1 CPU source's pixels are uploaded by the
  framework (`upload`), while a stage 2 CPU source writes the host's mapped
  `CpuPixels` slot directly and the host adopts it with one
  `UpdateSubresource` (still reported as `upload`).
- **Linux.** The presenter (`crates/nsh-render-linux`) is built on GTK 4
  through upstream `nsh-platform-linux`. `Frame::DmaBuf` frames are imported
  as `GdkDmabufTexture`s when GTK's GSK renderer and the display's
  `GdkDmabufFormats` support the format/modifier (reported as
  `PresentMode::DmaBuf`, `readbackBytes` 0, capture downloads the texture on
  demand). Portable RGBA8 `Frame::Readback` frames are shown in a
  `GdkMemoryTexture` drawn by the view's widget. The wgpu backend prefers a
  Vulkan-exported DMA-BUF target (`Frame::DmaBuf`, `PresentMode::DmaBuf`,
  `readbackBytes` 0) when the device supports `VK_EXT_external_memory_dma_buf`
  and `VK_KHR_external_memory_fd`: when the display advertises DRM format
  modifiers and `VK_EXT_image_drm_format_modifier` is available it exports a
  display-advertised tiled modifier (linear fallback), and it attaches an
  explicit sync-fd from an external signal semaphore when
  `VK_KHR_external_semaphore_fd` supports `SYNC_FD`. Otherwise it falls back to
  its CPU-readback target pool (`PresentMode::Readback`, a CPU source through
  `nsh_render::cpu::frame` reports `Upload`) and reports the real copy. The
  GTK presenter imports
  that fd on each plane with `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` (polling fallback)
  and negotiates an RGBA8/BGRA8 format fallback before CPU readback.
  `LinuxTargetPool` provides stage 2 host-owned RGBA8 `CpuPixels` slots for CPU
  sources and `TargetHandle::DmaBuf` slots for DMA-BUF-capable GPU sources
  (allocated through dynamically loaded `libgbm.so.1` on a DRM render node or
  linear `/dev/udmabuf` as the headless fallback, accepting
  `TargetSync::Ready`/`TargetSync::SyncFd`); `nsh-render-wgpu`'s `HostTargets`
  and `examples/vulkan-source` import those DMA-BUF slots into their own
  Vulkan images. A GTK frame-clock
  tick callback drives driven sources;
  a visible but clean source pauses that callback and resumes it when the
  source's wake listeners fire. GTK event controllers forward pointer, scroll,
  key, focus and text/IME input (`IMMulticontext` commit/preedit/cancel), pen
  pressure/tilt and side buttons, and multi-touch contacts (each active
  sequence gets its own pointer id), and the feature matrix, examples and
  capture follow the shared host rules.
  `examples/vulkan-source` runs on Linux with both `Frame::DmaBuf` and stage 2
  DMA-BUF host-target import. Headless Xvfb + lavapipe CI covers the Linux
  producer, pools, stage 2 import and stress/soak suites; validation against a
  real AMD/Intel/NVIDIA GPU under a Wayland or X11 compositor remains the final
  hardware-only check.
- **Web.** With an `nsh.json` `web.host`, the page creates a host-owned
  `<canvas>` (`nsh-render.surface`, NSH 0.9 `player.registerComponent`) whose
  visibility is driven by a browser `IntersectionObserver`. The scene
  vocabulary then renders with WebGPU straight into that canvas through the
  shared device — 4× MSAA resolved into the swap chain, `PresentMode::WebGpuCanvas`,
  `readbackBytes` 0 — with lazy `register_scene`
  initialization, `device.lost` automatic recovery and real WebGPU picking /
  auxiliary buffer queries. A CPU source writes the host's reusable RGBA8
  buffer and the pool presents it with one `putImageData` (`upload`). Without
  a `web.host`, the presenter keeps the stage 1 `<Image>` + PNG `Blob` URL
  path. Both built-in scenes and bare `Renderer` sources cross the same core
  presenter driven by `requestAnimationFrame`, mounted by `renderComponent`
  through `RenderHost`.
- **Tests.** The `nsh-render-cpu` software rasteriser draws and picks the same
  scene vocabulary deterministically without a GPU.

Input covers pointers (hover, enter/leave, multi-button chords, capture, pen
pressure/tilt and multi-touch), modifiers, portable keyboard mapping, scroll,
pinch/rotation, focus, text/IME (`NSTextInputClient` on macOS, command payloads
on Windows and web) and camera-generation tags. The Linux GTK host forwards
pointer, scroll, key, focus and text/IME input through GTK event controllers
and `IMMulticontext`, with pen pressure/tilt on pointer id 1 and each touch
contact on its own id from 2. The iOS UIKit host forwards direct touches and
Apple Pencil pressure/tilt as pointer input, pinch/hover/indirect-scroll
gestures and hardware `UIKey` presses. Runtime
picking (point, hover, box select, on-demand depth/normal/UV), `frameStats`
(including opportunistic GPU timestamps and p95 percentiles), revisioned shared
resource caching with memory budgets, device-loss recovery and zero-copy-safe
PNG capture work across macOS, iOS, Windows, Linux and the web.

## Limitations

- **Linux**: the `Frame::DmaBuf` contract, GTK `GdkDmabufTexture` import path,
  wgpu backend's Vulkan DMA-BUF producer (display-advertised modifiers with
  linear fallback) and explicit sync-fd handoff have landed.
  `crates/nsh-render-linux` presents `Frame::Readback` through GTK 4
  (`readback` for a GPU source, `upload` for a CPU source via
  `nsh_render::cpu::frame`), imports `Frame::DmaBuf` when GSK/display
  capability allows (`dmaBuf`, `readbackBytes` 0) with sync-fd import
  (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`, poll fallback), and offers a stage 2
  `LinuxTargetPool` of host-owned `CpuPixels` slots for CPU sources and
  `TargetHandle::DmaBuf` slots via dynamically loaded `libgbm.so.1` or
  `/dev/udmabuf` for GPU sources. The wgpu backend exports DMA-BUF targets
  through Vulkan external memory when the device supports it and otherwise
  falls back to CPU readback; `HostTargets` and `examples/vulkan-source` import
  Linux DMA-BUF host targets. Headless Xvfb + lavapipe CI covers these paths
  and the Linux stress/soak suites; DMA-BUF compositor import and explicit
  sync-fd still need validation on real AMD/Intel/NVIDIA Linux GPU/compositor
  hardware, the final hardware-only check.
- **Mobile:** the iOS presenter has landed (shared Apple IOSurface core, Stage 2
  `AppleTargetPool`, UIKit view and `CADisplayLink` clock with background
  pause, touch/Pencil/gesture/keyboard input) and is cross-checked on the iOS
  simulator/device targets; a real simulator or device demo run remains to be
  validated. Android (`AHardwareBuffer` / `SurfaceControl`) is not implemented
  yet (Phase 4).
- **Zero-copy presentation on Apple platforms and Windows is strict:**
  macOS and iOS accept `Frame::Surface` (IOSurface), Windows accepts `Frame::Shared` (shared
  D3D12 texture with `TexturePool`); `examples/vulkan-source` demonstrates both
  and, on macOS, Windows and Linux, also the stage 2 host-owned import. CPU sources
  use `nsh_render::cpu::surface` on macOS and iOS, `cpu::shared` on Windows and
  `cpu::frame` on Linux (all report the single upload as `upload`), or — with a
  stage 2 host pool — write the host's mapped `CpuPixels` slot directly (on
  Windows the host adopts it with one `UpdateSubresource`). `Frame::Readback` is
  the portable Linux GTK path and the web path, and exists under the test-only
  `readback-frames` feature on Apple/Windows; a native Apple/Windows target that
  cannot export fails explicitly instead of silently reading back.
- **Starter scene vocabulary scope:** supports flat/Lambert meshes, instanced
  draws, lines, 4× MSAA, HDR, premultiplied alpha and picking/aux queries —
  deliberately no textures, blending, multiple custom passes or custom shaders.
  `register_wgpu_scene` with a `WgpuScene` is the escape hatch.
- **Web zero-copy is landed:** an `nsh.json` `web.host` registers the
  `nsh-render.surface` component through NSH 0.9's `player.registerComponent`,
  and `WebTargetPool` presents a GPU source through `TargetHandle::WebCanvas`
  on the shared `GPUDevice` (`readbackBytes` 0, 4× MSAA) or a CPU source with
  one `putImageData`. Without a `web.host` the presenter automatically falls
  back to the stage 1 `<Image>` + PNG `Blob` URL path. Each `WebSceneRuntime`
  still owns its own WebGPU device domain.
- **Windows composed visibility & multi-monitor DPI (landed via upstream `longbridge/nsh#7852`/`#7853`/`#7854`):**
  composed Windows viewports now receive `placed(None)` on window hide/minimize
  (pausing the view via `set_visible(false)` and resetting cached placement
  state for restore), and `ts/render-component.ts` automatically forwards each
  window's reactive `currentWindow().state()?.scaleFactor ?? pixelRatio()` as
  `displayScale` (`nsh_render_windows::DISPLAY_SCALE_PROP`) so multi-monitor
  and embedded `AppView` hosts get exact per-window DPI without an `EnumWindows`
  walk (bare Rust hosts that omit `displayScale` retain the `window_scale()`
  fallback; non-composed `NSH_RENDER_NO_COMPOSE` viewports still rely on
  Direct2D's `GetDpi` and domain paint gating).
- **Cross-stack benchmark scope:** the published six-stack comparison covers
  one machine per platform and predates the Phase 1 scene/pacing speedups
  ([the report](docs/design/render-integration-benchmark-results.md));
  `crates/nsh-render-wgpu/tests/bench_regression.rs` guards the Phase 1
  draw-submission budget in CI.

## Running the demo

The workspace uses the `vendor/nsh` submodule and Rust `stable` (MSRV `1.98`,
edition 2024). With `nsh` on `PATH`:

```sh
nsh run examples/dcc-demo
```

Or through the vendored CLI:

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

The same command runs the demo on Windows. Drag or Alt+drag to orbit,
middle-drag to pan, wheel or trackpad pinch to zoom, and click the cube to
select it. The panel resets the camera, pauses the turntable and switches
between Lambert and flat shading.

### Web

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

This needs the `wasm32-unknown-unknown` target, the `llvm-tools` rustup
component (which provides the `llvm-ar` above) and a `wasm-bindgen-cli` matching
the vendored CLI (`0.2.129` today).

> **Note:** WebGPU requires a secure context — `localhost` / `127.0.0.1` or
> HTTPS. A LAN address is not one. From another machine, tunnel to the
> server's loopback port:
>
> ```sh
> ssh -N -L 18791:127.0.0.1:8791 user@host
> ```
>
> Then open `http://127.0.0.1:18791/`.

## Verification

```sh
scripts/verify.sh          # the full local matrix, 27 steps
scripts/verify.sh --quick  # fmt, clippy, tests and docs only
scripts/check-apps.sh      # nsh check and nsh build for all four examples
```

`verify.sh` runs formatting, clippy with `-D warnings`, the workspace tests, the
docs build (including empty-target doc checks), the demo host check, the app
check, the facade feature matrix, the Windows, wasm and iOS cross-checks (iOS
checks skip cleanly without Xcode's SDK or the targets), the standalone web
host check, the dependency-direction / vocabulary-free / renderer-removable
guards and the no-`readback-frames`-in-apps guard. A full run is 27 steps, and
`cargo test --workspace` runs the multi-viewport,
resize-storm, loss-storm, Rust↔TS protocol parity and throughput regression
suites. Each step logs under `target/verify/`.

The app check type-checks and bundles all four examples (`dcc-demo`,
`minimal-source`, `vello-source`, `vulkan-source`) with the NSH CLI. It finds
the CLI in `$NSH`, on `PATH` or in `vendor/nsh/target/debug/`, and skips when
there is none, because building the vendored CLI is a Rust build of its own.

### Headless rendering, parity and stress tests

The rendering, parity and stress tests need no window:

```sh
cargo test -p nsh-render-cpu --test golden              # software backend against committed golden image
cargo test -p nsh-render-wgpu --test neutral_parity     # wgpu and software backend draw the same scene
cargo test -p nsh-render-wgpu --test pick_parity        # point, hover, box, depth, normal and UV pick parity
cargo test -p nsh-render-wgpu --test line_pick_parity   # line occlusion across CPU, 1x wgpu and 4x MSAA
cargo test -p nsh-render-wgpu --test msaa_pick          # 4x MSAA render and auxiliary pick channels
cargo test -p nsh-render-wgpu --test bench_regression   # 1,000 / 10,000 draw batching and CPU budget
cargo test -p nsh-render-wgpu --test soak -- --ignored  # opt-in multi-viewport soak test
cargo test -p nsh-render-wgpu --test linux_dmabuf_stress -- --ignored  # opt-in Linux DMA-BUF extended soak
cargo test -p nsh-render-linux --lib targets::tests    # Linux target-pool concurrent resize stress
```

After an intentional rendering change, regenerate the image with
`NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden`.

### End-to-end smoke runs and diagnostics

Four scripts run the real thing; the macOS and Windows ones need an unlocked
GUI session.

```sh
scripts/smoke-macos.sh    # the demo in a temporary .app, captured to target/verify/smoke-macos.png
scripts/smoke-windows.ps1 # the demo on Windows, captured to target/verify/smoke-windows.png
scripts/smoke-linux.sh    # the demo's Linux host (Xvfb when no display), captured to target/verify/smoke-linux.png
scripts/smoke-web.sh      # headless Chrome over CDP, captured to target/verify/smoke-web.png
```

`smoke-macos.sh` exits with status 2 when the screen is locked.
`smoke-windows.ps1` builds the demo's Windows host on first use, starts the dev
server and launches the host with `NSH_RENDER_CAPTURE`; when it runs over SSH
(session 0) it starts the host in the interactive desktop session through a
temporary `schtasks /IT` task and deletes it afterwards. It exits with status 2
when no interactive desktop session exists.
`scripts/smoke-linux.sh [dcc-demo|minimal-source|vello-source|vulkan-source]`
builds the example's Linux host on first use, starts the dev server, launches
the host with `NSH_RENDER_CAPTURE` under `xvfb-run -a` when no display is set,
and waits for the PNG. It exits with status 2 when the `nsh` CLI or a
display/Xvfb is unavailable; on a machine with no `/dev/dri/renderD*` GPU node
it enables `NSH_RENDER_ALLOW_SOFTWARE=1` automatically for `dcc-demo`
(`SMOKE_ALLOW_SOFTWARE=1` opts any demo in).

`smoke-web.sh` drives the demo. The bare-source path packages on its own.
`nsh package --target web examples/minimal-source` builds the app's web
runtime, and the packaged page presents the source through the app's
`web-host.js` canvas (falling back to `<Image>` only without a `web.host`). A
packaged build keeps only what a static import referenced, which is why the app
imports its UI set for its side effect.

To capture the real Metal pipeline and AppKit composition:

```sh
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" \
  cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

The capture is written after the eighth presented frame;
`NSH_RENDER_CAPTURE_AFTER=<serial>` delays it. Four diagnostic switches exercise
recovery, visibility and picking:

```sh
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo       # destroy the device after frame 30
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo      # fail the first recovery retry
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo   # macOS: hide for 180 of every 360 ticks
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo           # log the scene's CPU pick at a position
```

### Continuous integration

GitHub Actions runs this matrix on every pull request and every push to `main`,
entirely on GitHub-hosted runners:

- **Linux (`ubuntu-latest`)**: installs GTK 4 / graphics development packages
  and runs `xvfb-run -a scripts/verify.sh --quick --portable` (format, clippy,
  portable tests including `nsh-render-linux`, docs, facade feature matrix, and
  architecture guards), then runs the wgpu, `dcc-demo` and `vulkan-source`
  suites under Xvfb with lavapipe and `--test-threads=1` (including the fast
  Linux DMA-BUF stress tests).
- **Windows (`windows-latest`)**: native tests for all Windows crates (including
  `nsh-render-windows` shared-texture & CPU target pools and `nsh-render-wgpu
  --features readback-frames`) plus `--all-targets` compilation checks.
- **macOS (`macos-15`)**: `scripts/verify.sh --quick --portable` (full macOS
  clippy, docs, and guards), the iOS simulator/device cross-checks (clippy,
  tests clippy, the readback feature check and docs; platform tests stay on the
  host job), and `cargo test -p nsh-render-apple -p nsh-render-macos`
  (`IOSurface` target pool, CPU/capture core and presenter unit tests). Real
  Metal GPU tests and the ignored multi-viewport `soak` suite run locally on
  physical macOS hardware via `scripts/verify.sh` and
  `cargo test -p nsh-render-wgpu --test soak -- --ignored`.

## Repository layout

| Crate / Path | Role |
| --- | --- |
| `crates/nsh-render` | Facade: re-exports the contract and pairs a backend with a platform (`components!`, `register_scene`, `register_wgpu_scene`, `register_renderer`) |
| `crates/nsh-render-core` | The bridge contract: renderer and presenter interfaces, updates, input (incl. text/IME), statistics, wire protocol and TS declaration generator |
| `crates/nsh-render-runtime` | The hosting contract: `Runtime`, `RuntimeSource`, options, readback |
| `crates/nsh-render-scene` | The starter scene vocabulary: `Scene`, `Frame` (single/instanced draws, picking/aux queries), `SelectionCoordinator` |
| `crates/nsh-render-wgpu` | The wgpu backend: device domain, revisioned resource cache, GPU profiler, workers, target pools (MSAA/HDR), presenters, picking, recovery |
| `crates/nsh-render-scene-wgpu` | The scene vocabulary recorded on wgpu (storage-buffer instancing, MSAA, on-demand ID/aux targets), shared by native and web |
| `crates/nsh-render-cpu` | Software backend (color, ID, depth/normal/UV picking) and its golden-image test |
| `crates/nsh-render-component` | Platform-independent host rules: props, capture, event forwarding, chord/multi-touch pointer adapter, portable keymap; native and web |
| `crates/nsh-render-linux` | Linux component: GTK 4 native component, `GdkMemoryTexture` readback and `GdkDmabufTexture` DMA-BUF presenter (explicit sync-fd import), frame-clock tick callback, GTK input controllers, capture, `cpu::frame` helper and stage 2 `LinuxTargetPool` (`CpuPixels` + DMA-BUF via `libgbm.so.1`/`/dev/udmabuf`) |
| `crates/nsh-render-apple` | Shared Apple core (macOS + iOS): IOSurface layout, Stage 2 `AppleTargetPool`, coalescing mailbox, `cpu::surface` upload, IOSurface PNG capture |
| `crates/nsh-render-macos` | macOS component: view, AppKit input/IME/touch, pause-when-clean `CADisplayLink` clock, capture (over `nsh-render-apple`) |
| `crates/nsh-render-ios` | iOS component: UIKit view, touch/Pencil/gesture/keyboard input, `CADisplayLink` clock with background pause, layer-tree capture (over `nsh-render-apple`) |
| `crates/nsh-render-windows` | Windows component: DirectComposition & drawn presenters, stage 2 target pools (shared D3D12 and CPU pixels), composed device-loss recovery, D3D11 staging capture, clock thread |
| `crates/nsh-render-web` | Web host: presenter, `Components` source table, `RenderHost` class, `WebTargetPool` (zero-copy WebGPU canvas + CPU `putImageData`); the `renderer` feature adds lazy WebGPU `WebSceneRuntime`, `device.lost` recovery and WebGPU picking |
| `examples/dcc-demo` | Full DCC demo: two viewports sharing a scene, TSX controls and live diagnostics |
| `examples/minimal-source` | Bridge-only app: one viewport, a driven CPU source on macOS, iOS, Windows, Linux and the web |
| `examples/vello-source` | Bring-your-own CPU vector renderer using `vello_cpu` |
| `examples/vulkan-source` | Bring-your-own Vulkan engine delivering zero-copy IOSurface (macOS), shared D3D12 (Windows) and DMA-BUF (Linux) frames, including stage 2 host-target imports on all three hosts |
| `ts/render-component.ts` | Shared viewport protocol (verified against `protocol.rs`) and web mount helper, as one module |

## Documentation

- [docs/architecture.md](docs/architecture.md) — crate boundaries, renderer contract, scene vocabulary, GPU lifetime, wire protocol and verification matrix.
- [docs/roadmap.md](docs/roadmap.md) — strategic direction (short-term DCC foundation, long-term BYOR zero-copy host) and phased status.
- [docs/design/phase-1-plan.md](docs/design/phase-1-plan.md) — completed Phase 1 (v0.2) work-package specification.
- [docs/design/target-handoff.md](docs/design/target-handoff.md) — Stage 2 host-owned render targets design (Phase 2).
- [docs/design/web-canvas.md](docs/design/web-canvas.md) — web zero-copy presentation (Route C, landed via NSH 0.9 `web.host` + Stage 2 targets).
- [docs/design/upstream-nsh-windows.md](docs/design/upstream-nsh-windows.md) — upstream `longbridge/nsh` Windows resolution record (`#7852`, `#7853`, `#7854`) and historical RFC/patch spec.
- [docs/design/render-integration-benchmark-results.md](docs/design/render-integration-benchmark-results.md) — six-stack integration benchmark results and methodology ([plan](docs/design/render-integration-benchmark.md)).
- [examples/dcc-demo](examples/dcc-demo) — runnable demo application.
