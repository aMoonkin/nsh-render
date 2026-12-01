# Integrating a renderer: how the five stacks do it, and how to measure

This note answers two questions before any benchmark code is written:

1. What does each of Electron, Tauri, egui, Qt Quick and Slint actually offer
   when an application already owns a renderer and wants its output inside a
   UI?
2. What can be measured fairly across them, and what cannot?

Everything below was read from the projects' own documentation and public
issues in November 2026; the links are the evidence.

## 1. The integration surface, per stack

The axis that matters is not frames per second. It is **what a frame has to
cross** between the renderer's device and the window, because that decides the
floor every other number sits on.

| Stack | How a foreign renderer's output gets in | Copies per frame | Who owns the GPU device |
|---|---|---|---|
| **nsh-render** | `Frame::Surface` (IOSurface) or `Frame::Shared` (D3D12 texture + fences); the presenter composites the visual itself | **0** — the compositor samples the producer's memory | the application; the host only opens what it is handed |
| **Electron** (OSR, shared texture since 33) | `webPreferences.offscreen.useSharedTexture`; `webContents.on('paint')` carries an `OffscreenSharedTexture` with a native `handle` and a `release()` | **1** — Chromium's own `CopyRequest`; the app then composes the texture itself and must release it | Chromium's GPU process |
| **Electron** (OSR, bitmap) | same event, `paint` image as a bitmap in shared memory | 2+ — GPU→CPU, then whatever the app does to show it | Chromium's GPU process |
| **Tauri** | none into the webview: no OSR. The supported shape is native rendering on the window with a transparent webview layered on top (`unstable` cargo feature) | not applicable — the two layers never share pixels | the application |
| **egui** (`egui_wgpu`) | `CallbackTrait::prepare` records your passes into egui's own encoder; `CallbackTrait::paint` draws inside egui's render pass. Or `register_native_texture` wraps your texture as an egui image | **0** when the device and format match; a registered texture is also 0 (sampled) | shared — egui hands you its `Device`/`Queue` |
| **Qt Quick** (`QQuickRhiItem`, 6.7, tech preview) | your `QQuickRhiItemRenderer` renders into a `QRhiTexture`; Qt samples it in the scene graph. The alternative "underlay" injects draws into the main pass | **0** CPU copies; the item path costs one extra pass + a sample. Underlay is cheaper but the content sits *behind* the whole scene | shared — QRhi is Qt's |
| **Slint** | `BorrowedOpenGLTextureBuilder` wraps a GL texture as a `slint::Image`; `SharedPixelBuffer` is the CPU path; a wgpu texture import exists but is behind `unstable-*` features | **0** on the GL path (same context only); 2+ on the CPU path | shared (GL) / the application (wgpu, unstable) |

Sources:

- Electron shared-texture OSR: [electron#42953](https://github.com/electron/electron/pull/42953)
  ("actually one, there's a CopyRequest of frame texture"), shipped in
  [v33.2.0](https://releases.electronjs.org/release/v33.2.0); the payload and
  its `release()` contract are documented in
  [offscreen-shared-texture.md](https://github.com/electron/electron/blob/main/docs/api/structures/offscreen-shared-texture.md).
- Tauri: [tauri#13740](https://github.com/tauri-apps/tauri/issues/13740)
  (maintainer: wry has no OSR and "probably won't ever"), and
  [tauri#8246](https://github.com/tauri-apps/tauri/issues/8246) for the
  native-window-plus-transparent-webview shape.
- egui: [`egui_wgpu::CallbackTrait`](https://docs.rs/egui-wgpu/latest/egui_wgpu/trait.CallbackTrait.html).
- Qt: [`QQuickRhiItem`](https://doc.qt.io/qt-6/qquickrhiitem.html) and the
  [RHI texture item example](https://doc.qt.io/qt-6/qtquick-scenegraph-rhitextureitem-example.html),
  which states the trade-off against the underlay approach in its own words.
- Slint: [`BorrowedOpenGLTextureBuilder`](https://docs.slint.dev/latest/docs/rust/slint/struct.BorrowedOpenGLTextureBuilder).

### What that means in practice

- **Only three of the five can take a foreign GPU frame without a CPU copy**:
  our presenters, egui and Qt (Slint only on the GL path). Electron's best mode
  still copies once inside Chromium and then asks the application to compose
  the texture and to release it.
- **Only two let content and UI share a rectangle**: ours and Qt's item path
  (egui's callback is also inside its own pass). Electron's OSR hands you a
  texture with no UI around it; Tauri has no sharing at all.
- **Multi-viewport** is where the ownership split shows: our pool and fences
  are per viewport with backpressure; egui and Qt render into one surface each
  frame.

## 2. What to measure, and what it will not tell you

A benchmark that ranks whole applications measures the toolkit's widget tree,
its text stack and its process model as much as its render integration. The
plan separates the two:

**Measured (per integration):**

| Metric | How | Why it is fair across stacks |
|---|---|---|
| Bytes crossing the CPU↔GPU boundary per frame | structural count from §1, cross-checked with our `frameStats.readbackBytes` and with Electron's `paint` payload kind | It is a property of the API, not of a machine |
| Host-thread CPU per frame | in-app timestamps around the present call, plus process CPU time from `getrusage` / `GetProcessTimes` | Same work on all stacks: one present |
| Frame latency (submit → on screen) | in-app: submit timestamp to the next `paint`/present callback; where the API exposes a fence, to the fence | Uses each stack's own "frame is up" signal |
| Pacing | inter-frame intervals over 60 s: mean, p99, count of > 20 ms gaps | Robust to the machine being busy |
| Startup to first frame | process start → first presented frame | Shows what the built-in parts cost |

**Not measured, on purpose:** end-to-end app performance, bundle size, memory
of the whole toolkit, language ergonomics. Those are real but they are not
attributes of the integration path.

**Absolute numbers are environment-specific.** A cautionary example from this
repository: a Windows machine whose compositor ran at 4 Hz (`DwmFlush`
measured 256 ms per call, in a process with no NSH code in it) produced
"11 fps" for every stack, including ones that never touch our code. Any result
is reported with the machine's compositor and refresh rate beside it, and a
run is only published when an independent `DwmFlush`/`CVDisplayLink` probe on
that machine shows a healthy rate.

## 3. The benchmark harness

One scene, one size, one duration, one CSV schema.

- **Scene**: the neutral scene this repository already ships for parity tests —
  an orange Lambert cube over a grid, one directional light, one camera that
  orbits at a fixed rate. `nsh-render-wgpu/src/neutral.rs` defines it; the
  competitors get a port with the same geometry, the same shader maths and the
  same orbit, so the GPU work is comparable.
- **Size and rate**: 1280×720 physical, 60 Hz, 60 s per run, after a 5 s warm-up.
- **CSV**: `run,stack,platform,frame,submit_ms,present_ms,host_cpu_ms,bytes_readback,note`.
- **Runner**: `run-all.sh` in [`nsh-bench`](https://github.com/aMoonkin/nsh-bench) runs the six applications one at a time and
  refuses to start while another one is running; each application writes the
  CSV itself, from its own frame loop, and `aggregate.py` turns the
  files into tables. The machine's compositor probe (`CVDisplayLink` rate on
  macOS, `DwmFlush` timing on Windows) is recorded beside each run.
- **Reporting**: [`render-integration-benchmark-results.md`](render-integration-benchmark-results.md)
  with one table per platform, the machine's facts beside each table, and the
  runs an adapter writes under its own `results/`, which stays out of the
  repository the way build output does.

## 4. Phases

| Phase | Work | Needs | Estimate |
|---|---|---|---|
| P0 | Scene spec, CSV schema, `run-all.sh`, the compositor probes, the Aqua runner | nothing new | 1 day |
| P1 | egui and Slint apps (both are Rust crates, no extra toolchain) | cargo only | 2 days |
| P2 | Electron (shared-texture OSR and the canvas fallback) and Tauri (native wgpu under a transparent webview) | Node.js + npm | 2 days |
| P3 | Qt Quick app (`QQuickRhiItem`, with the underlay variant for comparison) | Qt 6.7+ | 2 days |
| P4 | Results, methodology, and the reproducible recipe per stack | the above | 1 day |

P1 is deliberately first: it is the phase that can run on the machines this
repository already builds on, so the harness is proven before a Node or Qt
toolchain is added to the picture.

## 5. What could make the comparison unfair, and how it is handled

- **Different GPUs**: every run records the adapter and LUID/device name. Runs
  from different adapters are never put in the same table.
- **Different present models**: our macOS presenter composites through a
  layer, Qt through its scene graph, Electron through Chromium — the metric is
  the app's own submit→present, so each stack is measured on the signal it
  actually has, and the table says which signal that was.
- **Warm-up**: shaders, texture uploads and lazy device creation happen in the
  first seconds; the harness drops the first 5 s.
- **Toolkit work in the same frame**: all apps do the same UI work — a fixed
  header with the frame counter — so the comparison does not depend on how rich
  each toolkit's widget tree is.

## 6. Outcome (November 2026)

The benchmark was built and run in [`nsh-bench`](https://github.com/aMoonkin/nsh-bench): six applications, one scene,
one CSV, one machine, plus Slint's readback variant for the CPU floor. Numbers,
methodology corrections and threats to validity are in
[`render-integration-benchmark-results.md`](render-integration-benchmark-results.md).

Three claims in the plan did not survive contact with the runs:

- **`scripts/bench-render.sh` became `run-all.sh`**: the harness has to
  drive six applications, not one, and has to keep them apart in time.
- **submit→present is not a fair cross-stack metric.** §5 assumed the app's own
  present signal is comparable. It is not: Qt's `afterRendering` fires a vsync
  late, ours fires after the presenter, and egui, Slint, Tauri and Electron
  timestamp an enqueue. The results report the column as a per-stack signal and
  ranks stacks only by structural cost (bytes, readback) and within-stack
  variants.
- **Frame latency to the photon is out of reach of this method.** It needs a
  photodiode or a high-speed camera; the plan implied in-app timestamps would
  cover it.

The 32 px header also cannot sit above a 720-px viewport in a 720-px window; every
app measured a 1280×720 viewport in a 1280×752 window.
