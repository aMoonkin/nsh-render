[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

A render viewport for [Native Shell](https://github.com/longbridge/nsh)
applications. Register a renderer you already own as a `Renderer` and hand NSH
its frames, or describe a frame with the built-in `Scene` vocabulary and the
framework draws it. Both run on the same host: NSH owns the native view, the
render worker, the frame targets, input and presentation.

Three properties follow from that split, and each one is a reading rather than a
promise:

- **Zero-copy.** A finished frame reaches the screen as an IOSurface on Apple
  platforms and as a shared D3D12 texture on Windows; the presenter composites
  it without a pixel reaching the CPU. `frameStats` reports the path a frame
  actually took — `presentMode`, and `readbackBytes`, which stays 0 on both. A
  CPU renderer is not hidden by that number: the framework writes its pixels
  once into the same kind of surface and the frame reports `upload`.
- **One interface across platforms.** The same `Renderer` implementation, the
  same `components!` body and the same TSX mount a viewport on macOS, Windows
  and the web. Platform code lives in the host crates: an application names no
  `nsh-platform-*` crate and carries no `cfg` for the three targets.
- **Working out of the box.** `nsh run examples/dcc-demo` opens a working
  viewport: the scene vocabulary supplies the camera, the lights, the meshes,
  picking and the frame loop, so there is no device, swap chain or present path
  to write. `examples/minimal-source` is the smallest complete application, one
  Rust file and one TSX file, and it is the same code on all three platforms.

![The dcc-demo on macOS: two stacked viewports show the same scene, an orange Lambert cube over a grid, with a side panel to reset the camera, pause the turntable and switch shading, plus live present statistics below.](docs/images/macos.png)

![The same demo in the browser: the same two viewports and panel, presented on a WebGPU canvas, with the status panel reading Present WebGPU canvas at 60 fps.](docs/images/web.png)

## Bring your own renderer (`Renderer`)

A `Renderer` produces `Frame` values for a view: an IOSurface (`Frame::Surface`)
on Apple platforms, a shared D3D12 texture (`Frame::Shared`) on Windows, CPU
pixels (`Frame::Readback`) on the web. A CPU renderer on a native platform goes
through the framework's one upload — `nsh_render::cpu::surface`, or
`cpu::shared` on Windows — so its frames present the same way as a GPU engine's.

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

On the web, TSX mounts the registered source through the `RenderHost` class and
an `<Image>` presenting each frame as a PNG; on macOS and Windows the generated
hosts attach it to the native view.

### The loop and backpressure

The loop lives inside the engine. It takes a lease from the `FrameOutlet` before
it produces a frame and delivers when the frame is ready:

```rust
let Some(lease) = outlet.acquire() else { continue }; // backpressure
let pixels = engine.render(size);
// A CPU engine uses the framework's one upload; a GPU engine hands over its
// own Frame::Surface (macOS) or Frame::Shared over its TexturePool (Windows).
let frame = nsh_render::cpu::shared(size, &pixels)?; // macOS: cpu::surface
outlet.deliver(lease, frame);
```

A native build has one frame representation per platform. `Frame::Readback`
exists only on the web or under the test-only `readback-frames` feature, so a
GPU source that cannot export reports an error instead of quietly reading the
frame back.

### The contract in detail

- **Small.** Six methods across two traits (three on `Renderer`, three on
  `SourceView`), two structs and one registration. No serial, no generation, no
  id, no platform cfg. `set_visible`, `resize` and `shutdown` are required
  because they gate production; `id` and the loop refinements (`set_continuous`,
  `set_frame_rate`, `set_scale_factor`) are defaults the library already answers
  better. `examples/minimal-source` runs this shape end to end against a CPU
  gradient on macOS, Windows and the web.
- **Past a fixture.** `examples/vello-source` rasterises a vector scene on the
  CPU with `vello_cpu`. `examples/vulkan-source` brings a real Vulkan device
  (its own instance, pipeline and offscreen image) and delivers frames from its
  own loop: on macOS it renders into an `IOSurface` imported through
  `VK_EXT_metal_objects` and hands the host a Metal-backed `Frame::Surface`; on
  Windows it exports its image as a shared D3D12 resource and delivers
  `Frame::Shared` with its own `TexturePool`. Either way the compositor shows
  the frame with no CPU copy, and the device stays the application's.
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
directional light, triangle meshes with a flat or lambert material, and line
segments. `Frame::draw` returns a `DrawId`, `Frame::pick(position)` records a
pick and returns the id the frame assigned, and the answer arrives in
`Scene::picked`.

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

Implement `Scene`, then register it on both native platforms with one
`components!` body at the crate's root:

```rust
nsh_render::components!(fn register(components: &nsh_render::Components) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut options = RenderOptions::default();
        options.sample_count = 4; // a request; the backend may grant less

        nsh_render::register_scene(components, "app.viewport", options, MyScene::new);
    }
});
```

The macro stamps the two per-platform `#[native_components(...)]` entries the
generated hosts call and a web entry the crate's `#[native_module]` calls; the
application names no `nsh-platform-*` crate and imports nothing extra;
`nsh-core` is already its dependency for `#[native_module]`. The scene
registration is native-only (`register_scene` has no web arm yet), so it sits
under the `#[cfg]`; the demo's web path is its own `WebHost` class.

### Mounting it from TSX

The TSX side declares the viewport with
`renderComponent("app.viewport", { props, events })` from
`ts/render-component.ts`. That helper adds the host's own props (`paused`,
`frameRate`) and events (`deviceReady`, `deviceRecovered`,
`overloadRecovered`, `targetChanged`, `frameStats`, `error`) to the list, so the
shared protocol is written once instead of in every application.
`examples/dcc-demo` uses this mode end to end; the `nsh check` and `nsh build`
commands type-check and bundle it.

A bring-your-own-renderer viewport mounts on the web too. Pass `module`, the app
set's specifier, and import that set once for its side effect, so a packaged
build keeps it. On the web the helper resolves the set's `RenderHost` class and
presents the registered source through an `<Image>`; on macOS and Windows the
`module` and the import are inert. `examples/minimal-source` is the runnable
form:

```tsx
import "minimal-source/native";

const Viewport = renderComponent("app.viewport", {
  module: "minimal-source/native",
});
```

## How it compares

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

### 4. Where this crate is not the fastest

The scene vocabulary costs 8–20 µs per draw against 146–151 ns for the wgpu
stacks, because it clones and re-keys the mesh for every draw: a 60 Hz frame
holds 1,024 cubes from a pushing source or 56 from a driven one, against egui's
90,109. The seam is not the bottleneck; the renderer and the driven presenter
are, and both are measured in the report rather than assumed.

The method, the per-stack composition matrix, the latency figures and the
threats to validity are in [the
report](docs/design/render-integration-benchmark-results.md); the harness and
every run are in [nsh-bench](https://github.com/aMoonkin/nsh-bench).

## Platforms

- **macOS.** The wgpu backend renders with Metal into retained IOSurfaces shown
  as the layer's contents. Each view has its own `CADisplayLink` with visibility
  scheduling and frame-rate caps. A target that cannot be an IOSurface is an
  error; a CPU source's pixels are uploaded by the framework (`upload`).
- **Windows.** The wgpu backend renders with D3D12 into shared textures
  composited through a DirectComposition visual. A paint-gated clock paces the
  worker. A target that cannot be a shared texture is an error; a CPU source's
  pixels are uploaded by the framework (`upload`).
- **Web.** The scene vocabulary renders with WebGPU into an offscreen target
  read back as PNG bytes shown through a Blob URL. The host is the same renderer
  interface the native platforms use — a `RuntimeSource` handed to a presenter
  written against the core alone, driven by a `requestAnimationFrame` clock. A
  bare `Renderer` crosses the same presenter. The app's `components!`
  registration reaches the crate's `#[native_module]`, and `renderComponent`
  mounts each view through the `RenderHost` class and an `<Image>`.
- **Tests.** The `nsh-render-cpu` software rasteriser draws the same scene
  vocabulary.

Input is pointer, modifiers and keyboard, plus trackpad pinch on macOS; there is
no text input. Runtime picking, `frameStats` statistics, device-loss recovery
and PNG capture work on the native platforms.

## Limitations

- No Linux presenter. `FrameKinds::DMA_BUF` is declared; no `Frame` carries one
  and nothing presents it.
- No mobile targets.
- Native presenters show zero-copy frames only: an IOSurface on Apple platforms,
  a shared D3D12 texture on Windows. A GPU source must hand over one of those
  (`Frame::Surface`, or `Frame::Shared` with its own `TexturePool`);
  `examples/vulkan-source` demonstrates both. A CPU source uses
  `nsh_render::cpu::surface` / `cpu::shared`, the framework's one upload,
  reported as `upload`. `Frame::Readback` exists only on the web or under the
  test-only `readback-frames` feature, and a target that cannot export is an
  error, never a silent readback.
- The scene vocabulary is small. No MSAA (a 4x request is granted 1x and
  reported as a downgrade), textures, blending, multiple passes or custom
  shaders. `register_wgpu_scene` with a `WgpuScene` is the escape hatch.
- Performance is published for one machine, one scene and six stacks ([the
  report](docs/design/render-integration-benchmark-results.md));
  `scripts/verify.sh` is still the correctness check.
- Visibility is a domain-wide paint gate: a covered viewport keeps rendering
  while its domain paints. A composed viewport does not rebuild its device after
  a device loss.
- On web every scene viewport gets its own WebGPU device and every frame is
  presented as a PNG readback. There is no id pass, so picks are answered empty
  and the demo selects through its own CPU-side approximation, and a lost device
  is not yet rebuilt (the "web device-loss recovery" follow-up).

## Running the demo

The workspace uses the `vendor/nsh` submodule and its pinned Rust 1.98.1
toolchain. With `nsh` on `PATH`:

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
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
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
scripts/verify.sh          # the full local matrix, 22 steps
scripts/verify.sh --quick  # fmt, clippy, tests and docs only
scripts/check-apps.sh      # nsh check and nsh build for both examples
```

`verify.sh` runs formatting, clippy with `-D warnings`, the workspace tests, the
docs build, the demo host check, the facade feature matrix, the Windows and wasm
cross-checks, the dependency-direction check and the app check. A full run is 22
steps, and `cargo test --workspace` reports 184 tests. Each step logs under
`target/verify/`.

The app check type-checks and bundles both examples with the NSH CLI. It finds
the CLI in `$NSH`, on `PATH` or in `vendor/nsh/target/debug/`, and skips when
there is none, because building the vendored CLI is a Rust build of its own.

### Headless rendering tests

The rendering tests need no window:

```sh
cargo test -p nsh-render-cpu --test golden           # the software backend against a committed image
cargo test -p nsh-render-wgpu --test neutral_parity  # wgpu and the software backend draw the same scene
cargo test -p nsh-render-wgpu --test pick_parity     # both backends pick the same draw
```

After an intentional rendering change, regenerate the image with
`NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden`.

### End-to-end smoke runs and diagnostics

Two scripts run the real thing; both need an unlocked GUI session.

```sh
scripts/smoke-macos.sh   # the demo in a temporary .app, captured to target/verify/smoke-macos.png
scripts/smoke-web.sh     # headless Chrome over CDP, captured to target/verify/smoke-web.png
```

`smoke-macos.sh` exits with status 2 when the screen is locked.

`smoke-web.sh` drives the demo. The bare-source path packages on its own.
`nsh package --target web examples/minimal-source` builds the app's web
runtime, and the packaged page presents the source's frames through an
`<Image>`. A packaged build keeps only what a static import referenced, which
is why the app imports its UI set for its side effect.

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

GitHub Actions runs this matrix on every pull request and every push to `main`.
The Linux and Windows jobs run `scripts/verify.sh --quick --portable` and the
native Windows check on hosted runners; the macOS half (the workspace tests
against a real Metal device, the macOS presenter and the full clippy pass) runs
on a self-hosted runner.

That runner only accepts the repository owner's commits
(`github.actor == github.repository_owner`). A self-hosted runner executes
whatever code its workflow checks out, so a pull request from a fork stays on
the hosted runners.

## Repository layout

| Crate | Role |
| --- | --- |
| `crates/nsh-render` | Facade: re-exports the contract and pairs a backend with a platform (`components!`, `register_scene`, `register_wgpu_scene`, `register_renderer`) |
| `crates/nsh-render-core` | The bridge contract: the renderer and presenter interfaces, updates, input, statistics, wire protocol |
| `crates/nsh-render-runtime` | The hosting contract: `Runtime`, `RuntimeSource`, options, readback |
| `crates/nsh-render-scene` | The starter scene vocabulary: `Scene` and its draw list |
| `crates/nsh-render-wgpu` | The wgpu backend: device domain, workers, target pools, presenters, picking, recovery |
| `crates/nsh-render-scene-wgpu` | The scene vocabulary recorded on wgpu, shared by the native worker and the web runtime |
| `crates/nsh-render-cpu` | Software backend and its golden-image test |
| `crates/nsh-render-component` | Platform-independent host rules: props, capture, event forwarding, pointer adapter; native and web |
| `crates/nsh-render-macos` | macOS component: view, presenter, `CADisplayLink` clock, input |
| `crates/nsh-render-windows` | Windows component: presenters, DirectComposition, clock thread |
| `crates/nsh-render-web` | Web host: the presenter, the `Components` source table, the `RenderHost` class; the `renderer` feature adds the WebGPU scene runtime |
| `examples/dcc-demo` | The demo: a TSX workspace and the `native/` Rust crate |
| `examples/minimal-source` | A bridge-only app: one viewport, a driven CPU source on macOS, Windows and the web |
| `ts/render-component.ts` | The viewport protocol every application shares, and the web mount helper, as one module |

## Documentation

[docs/architecture.md](docs/architecture.md) covers the crate boundaries, the
renderer contract, the scene vocabulary, GPU lifetime and the wire protocol;
[docs/roadmap.md](docs/roadmap.md) tracks each planned piece.
[examples/dcc-demo](examples/dcc-demo) is the demo.
