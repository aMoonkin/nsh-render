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
- Metal targets render directly into retained, sRGB-tagged IOSurfaces shown as
  `CALayer.contents`; that path performs no per-frame CPU readback or pixel
  copy. Non-Metal/failed surface allocation falls back to asynchronous RGBA8
  readback into an sRGB `CGImage`.
- `examples/dcc-demo` in the standard NSH layout (a TSX app plus a
  `native/` Rust crate, detailed below): two viewports sharing one Metal
  device, pipeline and mesh buffers while keeping independent camera
  uniforms, depth and targets.

Windows, Linux, mobile, direct native backends and their shared-texture
presentation are subsequent work. Device-loss recovery and display-link pacing
also remain follow-up work. The public API is not stable. The demo's click selection is
intentionally simple; it does not implement ray picking yet.

## DCC example

The demo follows the standard NSH application layout.
`examples/dcc-demo/App.tsx` builds the workspace — header, two stacked
viewports, a right-hand property and display panel with buttons, and a
status bar — and declares the viewport with
`nativeComponent<Props, Events>("dcc.viewport", ...)`.
`examples/dcc-demo/native/` is the app's Rust crate. Its root
`native/src/lib.rs` declares `#[native_module("dcc-demo/native")]`, the
app's UI set, which is empty because every view is native, and
`#[native_components(macos)]`, which creates one `WgpuDeviceDomain` and
calls `nsh_render_macos::register_wgpu(components, "dcc.viewport", domain,
DccScene::default)`. `native/src/DccScene.rs` holds the scene, the shared
pipeline and mesh resources, the camera, input handling and the render
pass; it contains no layout code.

The two halves speak the native-component protocol. The `turntable`,
`paused` and `shading` props arrive as `SceneUpdate::Prop`; `paused` also
stops the view's continuous redraw, so a paused viewport presents only the
frames its updates cause. `ref.command("resetCamera")` arrives as
`SceneUpdate::Command`. Pointer and wheel input arrive as
`SceneUpdate::Input` without a JavaScript round trip. Results go back with
`cx.emit`: `deviceReady` (domain id and backend), `selectionChange`,
`cameraChange`, `frameStats` and `error`. Pixels never pass through
JavaScript; the presenter shows them. In the demo log both viewports report
the same device domain id and the Metal backend, and both log "render
target presentation: IOSurface (BGRA8Unorm)".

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
