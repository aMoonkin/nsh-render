# nsh-render

A work-in-progress native rendering extension for [Native Shell](vendor/nsh). It
lets an application implement a Rust `WgpuScene` while NSH owns the native
component, render worker, target pool, input transport and presentation.

## Current vertical slice

- Backend-neutral `SceneUpdate`, native input, bounded update queue and frames.
- An AppView-scoped `WgpuDeviceDomain`: lazy initialization on a scene worker,
  shared Device/Queue and a type-checked resource cache for pipelines, buffers
  and other application resources.
- A wgpu worker per view with ordered scene updates, three render/readback
  targets, backpressure and frame statistics.
- macOS `NativeComponent` registration with pointer, wheel, resize and DPI
  forwarding.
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
- `examples/dcc-demo` in the standard NSH layout (a TSX app plus a
  `native/` Rust crate, detailed below): two viewports sharing one Metal
  device, pipeline and mesh buffers while keeping independent camera
  uniforms, depth and targets.

Windows, Linux, mobile, direct native backends and their shared-texture
presentation are subsequent work. Display-link pacing also remains follow-up
work. The public API is not stable. The demo's click selection is
intentionally simple; it does not implement ray picking yet.

The engineering roadmap from this slice to a reliable render component is
in [docs/roadmap.md](docs/roadmap.md).

## DCC example

The demo follows the standard NSH application layout.
`examples/dcc-demo/App.tsx` builds the workspace — header, two stacked
viewports, a right-hand property and display panel with buttons, and a
status bar — and declares the viewport with
`nativeComponent<Props, Events>("dcc.viewport", ...)`.
`examples/dcc-demo/native/` is the app's Rust crate. Its root
`native/src/lib.rs` declares `#[native_module("dcc-demo/native")]`, the
app's UI set, which registers the `WebViewport` class the web build presents
through (see below), and `#[native_components(macos)]`, which creates one
`WgpuDeviceDomain` and calls `nsh_render_macos::register_wgpu(components,
"dcc.viewport", domain, DccScene::default)`. `native/src/scene.rs` holds the
scene both presentation paths share: the WGSL shader, the mesh and ground
grid, the orbit camera, input handling and the render pass.
`native/src/DccScene.rs` drives it on the macOS wgpu worker; it contains no
layout code.

The two halves speak the native-component protocol. The `turntable`,
`paused` and `shading` props arrive as `SceneUpdate::Prop`; `paused` also
stops the view's continuous redraw, so a paused viewport presents only the
frames its updates cause. `ref.command("resetCamera")` arrives as
`SceneUpdate::Command`. Pointer and wheel input arrive as
`SceneUpdate::Input` without a JavaScript round trip. Results go back with
`cx.emit`: `deviceReady` (domain id, backend and device generation),
`deviceRecovered` (generation, attempts and cause, after a restart),
`selectionChange`, `cameraChange`, `frameStats` and `error`. Pixels never
pass through JavaScript; the presenter shows them. In the demo log both
viewports report the same device domain id and the Metal backend, and both
log "render target presentation: IOSurface (BGRA8Unorm)".

## Web MVP: WebGPU in WebAssembly

NSH's web runtime has no native components, so
`nativeComponent("dcc.viewport")` stays an empty box there. The web MVP
presents the same scene through NSH's `<Image>` instead. `native/src/web.rs`
registers a `WebViewport` class in the app's UI set; the class renders one
offscreen frame per call with wgpu's WebGPU backend (`crates/nsh-render-web`),
reads it back into RGBA8 pixels and answers a `data:image/png;base64,` URL.
`App.tsx` keeps one instance per viewport and, once per animation frame while
the turntable runs (or when input, layout or prop changes make the scene
dirty), awaits `render(width, height, time)` and sets the answer as the
image's `src`. The image view keeps showing the last decoded frame until the
next one has decoded, so the presentation does not blank between frames. The
scene is the shared `native/src/scene.rs` the macOS path
compiles too, so shader, geometry, camera and shading modes match.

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

Drag in the viewport to orbit, use the wheel to zoom, click the cube to select
it, and use the NSH panel to reset the camera, pause the turntable or switch
material/normal colors.

## Test

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```

To exercise the real AppKit renderer and capture the window through the same
`cacheDisplayInRect:` mechanism used by NSH's native tests:

```sh
mkdir -p "$PWD/target"
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" cargo run --manifest-path vendor/nsh/Cargo.toml -p nsh-cli -- run "$PWD/examples/dcc-demo"
```

The capture is written after several presented frames. It exercises the real
wgpu/Metal pipeline and AppKit composition, unlike a headless screenshot.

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
