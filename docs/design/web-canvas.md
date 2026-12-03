# Zero-copy presentation on the web

Status: research; PNG bytes → Blob URL (WP4) is landed, and Route C zero-copy presentation is **deferred (upstream)** to **Phase 3** ([roadmap](../roadmap.md)). This note records what a true zero-copy path on the web
would need and which route is worth taking.

## 1. Where the web transport stands

A web viewport is an `<Image>` (vendor: `ts/render-component.ts`, the
`Image(imageProps)` call). The Rust presenter encodes every frame as PNG and
posts the bytes; the component wraps them in a `Blob` and sets the `<Image>`
`src` to an object URL (`URL.createObjectURL`). Each frame therefore crosses:

1. `copy_texture_to_buffer` (GPU → staging buffer),
2. buffer map (GPU → CPU),
3. row de-padding into a tight RGBA8 `Vec<u8>`,
4. PNG encode into a `Vec<u8>` (WP4; previously base64 into a `String`),
5. wasm → JS boundary (a `Uint8Array` copy into the JS heap),
6. `Blob` (a JS-side copy of the bytes),
7. browser PNG decode, then a GPU texture upload for the `<Image>`.

Seven copies and one codec pair. WP4 removes the base64 encode/decode and
the UTF-16 string hop (about three of the seven); it cannot remove the
readback itself, because a PNG has to be produced from CPU pixels.

The browser already ships a canvas, but NSH's render viewport cannot use it
today:

- `<Image>` is the only drawable the helper mounts. It takes a `src` URL.
- NSH's own canvas vocabulary (`vendor/nsh/crates/nsh-core/src/canvas.rs`)
  describes a draw list replayed by the platform; `CanvasOp::DrawImage`
  carries a `CanvasImage`, which is "a URL or an imported asset"
  (`canvas.rs:670`, `canvas.rs:831`), and the generated TypeScript binding is
  `drawImage(image: string | ImageAsset, ...)`
  (`vendor/nsh/crates/nsh-js/src/canvas.rs:1596`).
- There is no `putImageData` in the vocabulary or the JS face: a search of
  `vendor/nsh` finds none. A frame's pixels cannot be handed to a canvas as
  bytes at all — only as an encoded image URL or a registered asset.
- The web canvas replay loads `drawImage` URIs and paints them
  (`vendor/nsh/crates/nsh-platform-web/web/nsh.js:5411`), so even a canvas
  route would go through image decoding unless the upstream API grows a
  pixel-buffer path.

The renderer contract (`nsh-render-core::Renderer`) is already
transport-neutral: a source hands `Frame` values to a `FrameOutlet`, and the
web presenter chooses how to show them. The web presenter is written against
the contract alone, which is why the transport can change without touching
`Renderer`.

## 2. Candidate routes

### A. A real canvas element

Mount a `<canvas>` instead of `<Image>` and paint the frame with
`putImageData`/`drawImage`.

- **Upstream changes.** `nsh-platform-web` / `nsh-core` must expose a
  canvas drawable whose backing is a DOM canvas addressable from wasm, and a
  pixel-buffer entry point (`putImageData` or a `drawImage` overload that
  takes an `ImageData`/`ImageBitmap`). `render-component.ts` must mount it and
  apply the viewport's layout/pointer props. This is the largest upstream
  surface: today's canvas is a replayed draw list, not an imperative DOM
  surface, and there is no `putImageData`.
- **Renderer impact.** None; the presenter still receives `Frame::Readback`
  and writes pixels into the canvas. The transport stops at "CPU pixels", not
  at "zero copy".
- **Copies.** PNG encode and decode disappear, and the wasm→JS hop remains
  (pixels to `Uint8ClampedArray`/`ImageData`): about four copies, still a GPU
  readback.
- **Risks.** DOM canvas access from wasm needs an upstream element handle
  that does not exist; `putImageData` on a high-DPI canvas needs explicit
  scaling; a layout/pointer integration change for every web viewport.

### B. `OffscreenCanvas` + `transferControlToOffscreen`

Transfer a canvas to a worker and paint there, or hand the
`OffscreenCanvas` to WebGPU through `getContext("webgpu")`.

- **Upstream changes.** An offscreen canvas handle and a worker-capable
  drawable in NSH; the presenter would move (or the source would move) its
  encode/paint off the main thread.
- **Renderer impact.** None for painting pixels; a WebGPU route changes the
  backend: `nsh-render-web`'s `WebSceneRuntime` would render into the canvas
  texture instead of an offscreen target.
- **Copies.** Painting pixels: about four, like route A, but off the UI
  thread. WebGPU: removes the readback and the PNG codec entirely (GPU →
  canvas texture), the only near-zero-copy route.
- **Risks.** `transferControlToOffscreen` is one-shot per canvas; worker
  plumbing raises the lifecycle surface; NSH's web runtime is single-threaded
  today by design (`Send`/`Sync` are unsafe declarations over browser
  handles), so a worker route is a larger architectural change than it looks.

### C. Share the host's WebGPU device; render into `context.getCurrentTexture()`

The presenter owns a `GPUCanvasContext`; the source's `WgpuDevice`/`Queue`
renders into `context.getCurrentTexture()` each frame.

- **Upstream changes.** The web host must expose a canvas whose WebGPU
  context is reachable from the renderer, and `nsh-platform-web` must give the
  wasm side a `web_sys::HtmlCanvasElement`/`OffscreenCanvas` handle. This is
  the same missing handle as A/B, plus a device-sharing rule: the canvas
  context and the renderer must use the same `GPUDevice`.
- **Renderer impact.** Real. `Frame::Readback` is replaced by a
  "render into my target" hand-off — the stage-2 design in
  `docs/design/target-handoff.md` (host-owned targets). `Renderer::attach`
  would hand the source a target it draws into, or the source would accept a
  device supplied by the host.
- **Copies.** One: the GPU draws into the canvas texture, the browser
  composites it. No readback, no PNG, no wasm↔JS pixel copy.
- **Risks.** Requires the target-handoff API (stage 2) on web *and* native;
  `device.lost` recovery must rebuild the canvas configuration; sharing a
  device with a canvas is straightforward in WebGPU but is a new contract,
  not a presenter tweak.

## 3. Copy counts

| Route | GPU→CPU readback | PNG codec | wasm→JS pixels | Approx. copies |
|---|---|---|---|---|
| today (before WP4) | yes | encode + decode | base64 string | ~7 |
| WP4 (Blob URL) | yes | encode + decode | byte array + Blob | ~6 |
| A. canvas + putImageData | yes | none | byte array | ~4 |
| B. OffscreenCanvas paint | yes | none | byte array | ~4 |
| B/C. WebGPU canvas | no | none | none | ~1 |

## 4. Acceptance

- **Frame count.** `frameStats.displayed` must advance once per vsync while
  the view is visible; `scripts/smoke-web.sh` (CDP) already reads the page and
  captures a screenshot and can be extended to read `frameStats`.
- **Image correctness.** The captured page PNG must show the scene (the smoke
  script compares size and non-emptiness today; a pixel sample would
  strengthen it).
- **Statistics.** A canvas/WebGPU route should report a new
  `presentMode` (`upload` for a CPU paint path, or a web-specific
  zero-copy value) and `readbackBytes` 0 for the WebGPU route. Until then the
  web keeps reporting `readback`, and WP4 does not change that value.
- **Stability.** No frame pile-up under a slow display: the outlet's credits
  already bound a pushing source; a driven source coalesces ticks. A canvas
  route must keep the same backpressure.
- **Memory.** Object URLs are revoked when replaced (WP4); an `ImageBitmap`
  route must `close()` bitmaps.

## 5. Conclusion

- Take **WP4** now: it removes the base64/string copies with no contract
  change and no upstream dependency.
- Do **not** implement route A or B alone: painting pixels into a canvas
  still pays the GPU readback, and the upstream pixel-buffer API does not
  exist, so the win is smaller than the contract churn.
- The only destination that removes the readback is **route C**, and it is
  the web half of the stage-2 "host-owned target" design. It should be
  pursued together with `docs/design/target-handoff.md`, not before it. The
  concrete upstream requirement to record: a wasm-addressable canvas handle
  whose WebGPU context can be configured by the renderer, plus a host-supplied
  `GPUDevice`.
