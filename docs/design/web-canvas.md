# Zero-copy presentation on the web

Status: **landed** — Route C, built on NSH 0.9's `player.registerComponent`
and the Stage 2 `ViewBinding::targets` contract. A GPU source now configures a
`wgpu::Surface` over a host-owned `<canvas>` and presents through the browser's
swap chain with no GPU→CPU readback, no PNG and no `Blob` URL; a CPU source
writes into a 2D canvas with one `putImageData` (`PresentMode::Upload`). Without
a `web.host` module the presenter keeps the stage 1 `<Image>` + PNG `Blob` URL
path, so an app that configures nothing still renders.

The route selection this note originally recorded is kept in
[§3](#3-why-the-other-routes-were-rejected) as history: A/B still pay the GPU
readback, and only C removes it.

## 1. Landed architecture

### 1.1 The host component: `nsh-render.surface`

NSH 0.9 exposes `player.registerComponent`, so the page can register the DOM
element a viewport presents into. `ts/web-host.js` (copied per app as
`web-host.js`, and referenced from `nsh.json`'s `web.host`) registers one
factory under `nsh-render.surface`:

- The factory creates a pristine `<canvas>` with `pointer-events: none`, so
  the app's outer `<View>` keeps every pointer, wheel, touch and key event.
- It emits `surfaceReady` with the element's DOM id once the host sends the
  `surfaceId` prop (the element is in the DOM by then).
- A browser `IntersectionObserver` drives `visibilityChange`, which the Rust
  host turns into the source's visible/hidden state.
- `createHost(player)` registers the component before the app starts.

`nsh.json` opts an app into the canvas path with:

```json
"web": { "host": "web-host.js" }
```

`ts/web-host.js`, `examples/dcc-demo/web-host.js` and
`examples/minimal-source/web-host.js` carry the same file. `vello-source` is
macOS/Windows-only, so it has no web host.

### 1.2 The contract: `TargetHandle::WebCanvas`

The presenter resolves the attached canvas to an opaque `surface_id` and
attaches a `WebTargetPool` on `ViewBinding::targets`. A source that finds the
pool acquires an `AcquiredTarget` and resolves its handle:

```rust
TargetHandle::WebCanvas { surface_id }
```

`nsh_render_web::canvas_for_surface(surface_id) -> Option<web_sys::HtmlCanvasElement>`
clones the live element for that id. It is exported at the crate root under
`#[cfg(target_arch = "wasm32")]` **regardless of the `renderer` feature**, so a
bring-your-own-renderer WebGPU/WebGL source built with
`nsh-render-web --no-default-features` can resolve the handle too. The
registry entry is removed when the pool is dropped.

### 1.3 `WebTargetPool`

One pool backs one attached view. Its backing is chosen once from the source's
preferred presentation mode and stored as a single `PoolBacking` value:

- **`WebGpu`** — a GPU source (capabilities advertise
  `PresentMode::WebGpuCanvas` / `FrameKinds::WEBGPU_CANVAS`). The built-in
  `WebSceneRuntime` creates a `wgpu::Surface` over the canvas from the domain's
  shared `Instance` and configures it on the domain's shared `Device`/`Queue`,
  so the source and the canvas composite on one device. The runtime picks a
  non-sRGB `Rgba8Unorm`/`Bgra8Unorm` format (the neutral renderer writes linear
  values), renders at 4× MSAA into a cached multisampled attachment, resolves
  into the swap-chain texture and calls `present()` — zero copies. It reports
  `PresentMode::WebGpuCanvas` and `readbackBytes = 0`.
- **`Cpu2d`** — a CPU source. The pool hands out a reusable RGBA8 buffer via
  `TargetHandle::CpuPixels`; on submit it writes the finished buffer into the
  2D context with one `putImageData`. That is the framework's one upload copy,
  reported as `PresentMode::Upload` with `readbackBytes` equal to the target
  bytes — never a GPU readback and never a PNG encode.

The pool leases exactly one target slot: `acquire` flips an `AtomicBool` with
`compare_exchange(false, true, …)` and returns `None` while the slot is out,
and `submit`/`release` clear it, matching `AppleTargetPool` and
`WindowsTargetPool`. A resize bumps the pool generation before the source hears
about it; the canvas's intrinsic size follows the new extent first.

Capture is on demand. A normal GPU frame records nothing extra; only a queued
`commands::capture` copies the swap-chain texture into a one-shot staging
buffer and encodes the PNG after the map resolves. The copied texels are
encoded with the surface's `AlphaMode`, so a premultiplied surface captures
correctly.

### 1.4 Fallback: stage 1 `<Image>` + PNG `Blob` URL

When `nsh.json` has no `web.host`, no `nsh-render.surface` component exists, no
canvas is attached, and the presenter uses the stage 1 path: the source hands
the outlet a `Frame::Readback`, the Rust side encodes it as PNG, and
`ts/render-component.ts` shows the bytes through an `<Image>` with a `Blob`
object URL. This path remains the automatic behavior for an app that configures
nothing; the two paths share the same presenter, clock, statistics, picking and
capture APIs.

## 2. Copy counts

| Route | GPU→CPU readback | PNG codec | wasm→JS pixels | Approx. copies |
|---|---|---|---|---|
| stage 1 (before WP4) | yes | encode + decode | base64 string | ~7 |
| stage 1 (PNG Blob URL) | yes | encode + decode | byte array + Blob | ~6 |
| A. canvas + `putImageData` | yes | none | byte array | ~4 |
| B. `OffscreenCanvas` paint | yes | none | byte array | ~4 |
| **C. WebGPU canvas (landed)** | **no** | **none** | **none** | **~1** |
| Stage 2 CPU canvas (`putImageData`) | no GPU readback | none | byte array | ~1 upload |

## 3. Why the other routes were rejected

The earlier analysis is still the reason the implementation is C and not A/B:

- **Route A** (a real `<canvas>` painted with `putImageData`/`drawImage`) still
  pays the GPU readback; it removes the PNG codec, not the expensive copy.
  NSH's canvas vocabulary is a replayed draw list with no pixel-buffer entry
  point, so it also needed new upstream API.
- **Route B** (`OffscreenCanvas` + `transferControlToOffscreen`) paints off the
  UI thread but still pays the readback. A worker route is also a larger
  architectural change than it looks: the web runtime is deliberately
  single-threaded (`Send`/`Sync` are unsafe declarations over browser handles).
- **Route C** shares the host's device and renders into the canvas texture, so
  the browser composites the rendered pixels directly. That is the only route
  that removes the readback, PNG codec and pixel copies.

The missing upstream piece for C was a wasm-addressable canvas handle. NSH 0.9's
`player.registerComponent` supplies it: the page creates the element and the
Rust host resolves it by id.

## 4. Acceptance

- **Frame count.** `frameStats.displayed` advances once per presented frame
  while the view is visible. `scripts/smoke-web.sh` drives the dcc demo in
  headless Chrome over CDP, reads the status panel and captures
  `target/verify/smoke-web.png`.
- **Image correctness.** The captured page shows two live WebGPU canvases, the
  `Present · WebGPU canvas` label, `readback 0 B`, `MSAA 4×` and zero console
  errors.
- **Statistics.** The GPU canvas reports `presentMode: "webgpuCanvas"` and
  `readbackBytes: 0`; the CPU canvas reports `presentMode: "upload"` with the
  one upload measured.
- **Backpressure.** The outlet's credits bound a pushing source and the driven
  clock coalesces ticks, exactly as on the native hosts; a rented canvas slot
  is exclusive.
- **Memory.** Stage 1 object URLs are revoked when replaced; captures allocate
  one one-shot staging buffer per request and no normal frame allocates one.
