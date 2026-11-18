# nsh-render

A work-in-progress native rendering extension for [Native Shell](vendor/nsh). It
lets an application implement a Rust `WgpuScene` while NSH owns the native
component, render worker, target pool, input transport and presentation.

## Current vertical slice

- Backend-neutral `SceneUpdate`, native input, bounded update queue and frames.
- A wgpu worker with asynchronous device creation, ordered scene updates,
  three render/readback targets, backpressure and frame statistics.
- macOS `NativeComponent` registration with pointer, wheel, resize and DPI
  forwarding.
- RGBA8 asynchronous readback into an sRGB `CGImage`. **This is not yet the
  IOSurface zero-copy presenter.**
- `examples/dcc-demo`: an NSH properties panel around a depth-tested, lit 3D
  cube and grid, with orbit/zoom, selection, material/normal colors and a
  turntable.

Each mounted view currently opens its own device/worker. A shared device domain,
Windows, Linux, mobile, direct native backends and shared-texture presentation
are subsequent work. The public API is not stable. The demo's click selection is
intentionally simple; it does not implement ray picking yet.

## Run

The workspace uses the `vendor/nsh` submodule and its pinned Rust 1.98.1 toolchain:

```sh
cargo run -p nsh-dcc-demo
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
NSH_RENDER_CAPTURE="$PWD/target/dcc-demo.png" cargo run -p nsh-dcc-demo
```

The capture is written after several presented frames. It exercises the real
wgpu/Metal pipeline and AppKit composition, unlike a headless screenshot.
