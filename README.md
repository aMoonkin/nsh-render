[English](README.md) | [简体中文](README.zh-CN.md)

# nsh-render

A native render viewport for [Native Shell](vendor/nsh) applications:
describe a frame with the backend-neutral `Scene` vocabulary and NSH
renders it, or bring your own renderer and hand NSH frames through the
`FrameSource` seam. Either way NSH owns the native component, the render
worker, the target pool, input transport and presentation.

## Status: early

- Every crate is `0.1.0` and has never been published; an application
  depends on this repository by path. The Rust API and the TSX wire
  protocol change without notice — there is no compatibility promise.
- macOS is the exercised platform: development and the full verification
  matrix run there. Windows is cross-checked on every full verify run and
  verified manually on a separate machine. The web presenter is an MVP.
- Read [Known gaps and risks](#known-gaps-and-risks) before building on this.

## Two ways to use it

| You have… | Implement | Register with |
|---|---|---|
| no renderer, or want the framework's | a `Scene`: what one frame draws | `register_component` |
| your own renderer (Vulkan, Metal, a custom engine) | a `FrameSource`: where frames come from | `register_source` |

Both need one dependency (`nsh-render`) and one registration call inside
the app's `#[native_components(...)]` function, on macOS and Windows. The
two contracts do not meet: a `FrameSource` never mentions a scene, a draw
id or a backend type, and the scene vocabulary never mentions a device or
a platform.

### Simple mode: describe a scene

`Scene` describes one frame — a clear color, one camera, one directional
light, triangle meshes with a flat or lambert material, and line
segments — and the framework renders it (wgpu on the native platforms, a
software rasteriser in the tests). Picking is part of the vocabulary:
`Frame::draw` returns the mesh's `DrawId`, `frame.pick(request_id,
position)` records a pick, and the answer arrives in `Scene::picked`.

```rust
use nsh_render::prelude::*;
use nsh_render::scene::Frame; // the draw list, not the presenter frame

const IDENTITY: [[f32; 4]; 4] =
    [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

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

impl SceneEvents for MyScene {} // this scene produces no business events
```

```rust
let mut options = RenderOptions::default();
options.sample_count = 4; // a request: the backend may grant less
nsh_render::register_component(components, "app.viewport", options, MyScene::new);
```

The TSX side declares the viewport with `nativeComponent("app.viewport")`.
`examples/dcc-demo` is this mode end to end.

### Bring your own renderer

A `FrameSource` produces `nsh_render::Frame` values for a view: CPU pixels
on any platform, an IOSurface on Apple platforms, a shared D3D12 texture
on Windows. The host owns the view and the presenter; the source owns the
device, the resources and — unless it asks to be driven — its own loop.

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
nsh_render::register_source(components, "app.viewport", MyEngine);
```

- `FrameClock::Driven` means NSH ticks you (`tick(now, interval)`), which
  is what the built-in wgpu backend does. `Pushing` means the platform
  only reports visible or hidden, size and scale, and your loop produces
  when it has a frame.
- The lease is the backpressure: a pushing source never runs more than
  the pool's three slots ahead of the presenter, and a hidden or
  zero-sized view receives no work.
- A bare frame source gets no business updates or input (`updates: None`)
  and no picking; those belong to the scene layer.
- Capabilities, leases and the release rule are the contract: [docs/architecture.md](docs/architecture.md), "Frame sources".

## What works today

| Area | State |
|---|---|
| Backends | wgpu (Metal, D3D12, WebGPU) and a deterministic software rasteriser; both draw the same neutral scene vocabulary |
| macOS presenter | Metal renders into retained IOSurfaces shown as `CALayer.contents` — no per-frame CPU copy; asynchronous RGBA8 readback is the fallback |
| Windows presenter | D3D12 shared texture through a DirectComposition visual — no CPU copy; CPU readback is the fallback |
| Web presenter | An offscreen WebGPU frame read back as a PNG data URL, shown through `<Image>` |
| Frame clock | Per-view display link with visibility scheduling and frame-rate caps on macOS (14+); a domain-wide paint-gate clock thread on Windows |
| Input | Mouse buttons, modifiers, ANSI keyboard (no text input) and trackpad pinch on macOS; pointer and wheel on Windows |
| Picking | `Frame::pick` answered through an on-demand id pass on both backends; a CPU ray fallback for the web host |
| Recovery | A lost device, a failed frame or a failing `setup`/`render` restarts the worker with backoff; the app sees `error`, then `deviceReady` and `deviceRecovered` |
| Statistics | A `frameStats` event: frame counters, skip reasons, the live presenter mode, target and pool occupancy, per-second timings |
| Capture | `NSH_RENDER_CAPTURE` writes a presented frame as a PNG (macOS and Windows) |
| Tests | Software-backend golden image, two-backend render and pick parity, frame-source seam tests, queue and protocol unit tests |

## Known gaps and risks

- **No Linux presenter.** `FrameKinds::DMA_BUF` is declared in the
  contract, but no `Frame` variant carries one and nothing presents it.
- **No mobile.** iOS and Android are not started.
- **The frame-source seam has one real implementation.** The built-in
  wgpu backend crosses it through `RuntimeSource`; the only other
  implementations are test fixtures. No external Vulkan, Metal or custom
  engine has been integrated yet.
- **A bare `FrameSource` receives no input, no business updates and no
  picking.** Those belong to the scene layer and are deliberately out of
  this version.
- **The neutral vocabulary is small on purpose.** No MSAA (a 4× request
  is granted 1× and reported as a downgrade), no textures, no
  transparency or blending, no multi-pass rendering and no custom
  shaders. The escape hatch is `register_wgpu` with a custom `WgpuScene`.
- **No CI.** Every check is a local script (`scripts/verify.sh` and the
  two smoke scripts); nothing runs on push.
- **No performance baselines.** No numbers are published; measure on your
  own workload.
- **Windows verification is manual**, and the Windows machine is not
  always available. Two presenter paths are verified by construction
  rather than by a run, a composed viewport does not rebuild its own
  device after a device loss, and visibility is a domain-wide paint gate
  — a covered viewport of a painting domain still renders.
- **The web presenter is an MVP.** Each viewport owns its own WebGPU
  device, every frame crosses as a PNG data URL, and WebGPU plus a secure
  context is mandatory.

## Try it

The workspace uses the `vendor/nsh` submodule and its pinned Rust 1.98.1
toolchain. With the `nsh` CLI on your PATH:

```sh
nsh run examples/dcc-demo
```

or through the vendored CLI directly:

```sh
cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

The same command runs the demo on Windows. Drag (or Alt+drag) in the
viewport to orbit, middle-drag to pan, use the wheel or a trackpad pinch
to zoom, click the cube to select it; the panel resets the camera, pauses
the turntable and switches between Lambert and flat shading.

### Web

```sh
AR_wasm32_unknown_unknown="$HOME/.rustup/toolchains/1.98.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar" \
CC_wasm32_unknown_unknown=clang \
  nsh run --target web examples/dcc-demo
```

Prerequisites: the `wasm32-unknown-unknown` target, the `llvm-tools`
rustup component (it provides the `llvm-ar` above) and `wasm-bindgen-cli`
matching the vendored CLI's recorded version (`cargo install
wasm-bindgen-cli --version 0.2.129` today). Open the printed address in
a browser with WebGPU.

WebGPU needs a secure context: the loopback address is one, the machine's
LAN address is not. From another machine, either put an HTTPS endpoint in
front of the dev server or tunnel to its loopback port:

```sh
ssh -N -L 18791:127.0.0.1:8791 user@host
```

then open `http://127.0.0.1:18791/`.

### Verify

```sh
scripts/verify.sh          # the full local matrix; exits non-zero on failure
scripts/verify.sh --quick  # host-only: fmt, clippy, tests, docs
```

`verify.sh` runs formatting, clippy with `-D warnings`, the workspace
tests, the docs build, the demo host check, the facade feature matrix,
the Windows and wasm cross-checks and the dependency-direction check;
every step logs under `target/verify/`. The rendering tests run without a
window:

```sh
cargo test -p nsh-render-cpu --test golden            # software backend vs the committed golden image
cargo test -p nsh-render-wgpu --test neutral_parity   # the same scene on wgpu and software, same pixels
cargo test -p nsh-render-wgpu --test pick_parity      # the same picks, the same answers (macOS)
```

Regenerate the golden image only after an intentional rendering change:
`NSH_RENDER_CPU_UPDATE_GOLDEN=1 cargo test -p nsh-render-cpu --test golden`.

Two smoke scripts run the real thing (both need an unlocked GUI session):

```sh
scripts/smoke-macos.sh   # demo in a temporary .app, captured to target/verify/smoke-macos.png; SKIP (exit 2) if the screen is locked
scripts/smoke-web.sh     # headless Chrome over CDP waits for real frames, saves target/verify/smoke-web.png
```

To capture the real wgpu/Metal pipeline and AppKit composition yourself:

```sh
mkdir -p "$PWD/target"
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

The capture is written after the 8th presented frame
(`NSH_RENDER_CAPTURE_AFTER=<serial>` delays it). Four diagnostic switches
exercise recovery, visibility and picking in a real run (off by default):

```sh
NSH_RENDER_FORCE_DEVICE_LOST=30 nsh run -v examples/dcc-demo     # destroy the device after frame 30; watch deviceRecovered
NSH_RENDER_FORCE_SETUP_FAILURE=2 nsh run -v examples/dcc-demo    # fail the first recovery retry's setup once
NSH_RENDER_FORCE_HIDDEN=180,destroy nsh run -v examples/dcc-demo # macOS: hidden 180 ticks every 180; `,destroy` also kills the device at the first hide
NSH_RENDER_PICK_AT=0.5,0.45 nsh run -v examples/dcc-demo         # run the scene's CPU ray pick at a position and log the id
```

## Where the pieces live

| Crate | Role |
|---|---|
| `crates/nsh-render` | The facade an application depends on: re-exports the contract and pairs the backend with the platform (`register_component`, `register_wgpu`, `register_source`) |
| `crates/nsh-render-core` | The backend-neutral contract: the scene vocabulary, the frame-source and presenter seams, options, input, statistics and the wire protocol |
| `crates/nsh-render-wgpu` | The wgpu backend: the device domain, scene workers, target pools, presenters, picking and recovery |
| `crates/nsh-render-scene-wgpu` | The neutral draw vocabulary recorded on wgpu; shared by the native worker and the web presenter |
| `crates/nsh-render-cpu` | The deterministic software backend and its golden-image test |
| `crates/nsh-render-component` | The platform-independent host rules: props, capture, event forwarding, the pointer adapter and the pre-spawn queue |
| `crates/nsh-render-macos` | The macOS native component: the view, the presenter's display side, the display-link clock and input |
| `crates/nsh-render-windows` | The Windows native component: the shared-texture and readback presenters, DirectComposition and the clock thread |
| `crates/nsh-render-web` | The WebGPU offscreen presenter (PNG data URL) |
| `examples/dcc-demo` | The demo application: a TSX workspace plus the `native/` Rust crate |

## Docs

- [docs/architecture.md](docs/architecture.md) — crate boundaries, the frame-source contract, the scene vocabulary, GPU lifetime rules, the wire protocol and the verification matrix.
- [docs/roadmap.md](docs/roadmap.md) — the engineering plan from this slice to a reliable render component, with per-item status.
- [examples/dcc-demo](examples/dcc-demo) — the working example of the simple mode.
