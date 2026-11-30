# Renderer-integration benchmark: results

Six stacks drew the same scene on the same machine, one at a time, and recorded
what their integration cost. The plan is in
[`render-integration-benchmark.md`](render-integration-benchmark.md), the rules
every run follows are in [`../../bench/CONTRACT.md`](../../bench/CONTRACT.md),
and the raw runs are in `bench/results/`.

- Machine: Apple M6 (10-core GPU), 1920×1080 at 60 Hz, macOS 27.0.1, 32 GiB.
- Run: 5 s warm-up discarded, 60 s measured, 1280×720 viewport, vsync on.
- Order: every stack ran alone. `bench/run-all.sh` refuses to start while another
  benchmark application is running, because six GPU applications sharing one
  compositor measure the contention, not the stack.
- Compositor probe: 59.5–60.0 callbacks per second on every run, within 10% of
  the display's rate, so no run is marked unreliable.

## The numbers

```text
$ python3 bench/aggregate.py

### macos

| stack | frames | fps | interval p99 (ms) | interval max (ms) | intervals > 20 ms | stack's own submit→present (ms) | host CPU per frame (ms) | GPU→CPU per frame (KiB) | compositor Hz |
|---|---|---|---|---|---|---|---|---|---|---|
| egui | 3600 | 60.0 | 17.0 | 17.2 | 0 | 0.44 | 0.43 | 0 | 60.0 |
| electron | 3601 | 60.0 | 18.6 | 18.8 | 0 | 0.06 | - | 0 | 60.0 |
| nsh | 3599 | 60.0 | 16.7 | 17.2 | 0 | 5.12 | 4.11 | 0 | 60.0 |
| qt | 3600 | 60.0 | 17.1 | 23.8 | 1 | 16.47 | 0.24 | 0 | 60.0 |
| slint | 3600 | 60.0 | 16.7 | 16.7 | 0 | 0.36 | 0.36 | 0 | 59.5 |
| slint-copy | 3600 | 60.0 | 16.7 | 16.8 | 0 | 6.09 | 5.80 | 3600 | 59.5 |
| tauri | 3600 | 60.0 | 17.0 | 17.2 | 0 | 0.26 | 0.25 | 0 | 60.0 |
```

## What these columns do and do not say

**fps: nothing.** Every stack is vsync-bound at 60 Hz and stays there for 60 s.
A 720p cube is far below any of these stacks' limits. The interesting question
was never "who is faster" at this size; it is what a stack charges you to put a
GPU frame inside its UI, and that shows up in the columns below.

**GPU→CPU per frame: the one structural number.** Zero for six of seven runs.
`slint-copy` is 3600 KiB per frame — 1280×720×4 bytes exactly — which is the
readback the column exists to catch, and it validates the measurement: the app
does one `glReadPixels` and the CSV shows it to the byte.

**submit→present: not comparable across stacks.** The contract asks each stack
for "its own present signal", and they are different events:

| stack | what its timestamp is | how to read the number |
|---|---|---|
| qt | `QQuickWindow::afterRendering`, after the scene graph submitted | one vsync after the CPU frame: 16.47 ms ≈ 60 Hz |
| nsh | host consumption of the frame the presenter made current | presenter cost plus one host hop: 5.12 ms |
| egui | start of the next pass, after eframe returned | enqueue time: 0.44 ms |
| slint | `AfterRendering`, before `present_surface` | enqueue time: 0.36 ms |
| tauri | after `surface.present()` returns | enqueue time: 0.26 ms |
| electron | `gl.finish()` in the rAF that drew | lower bound, CPU-side: 0.06 ms |

Qt's number is large because its signal is late, not because Qt is slow;
electron's is small because nothing has been handed to a compositor yet. Only
comparisons *within* a stack are meaningful, e.g. `slint` 0.36 ms against
`slint-copy` 6.09 ms for the same scene and the same window.

**host CPU per frame: directional.** Also a different measurement per stack —
thread CPU for egui, slint, qt and tauri; presenter time averaged over the last
second for nsh; unavailable in the renderer process for electron (`-1`). It
separates `slint` (0.36 ms) from `slint-copy` (5.80 ms), which is the same code
with and without the readback, and it should not be used to rank stacks against
each other.

## What each stack had to do

| stack | path measured | device | CPU copies per frame | source |
|---|---|---|---|---|
| nsh | `Frame::Surface` → IOSurface → DirectComposition/Metal layer | app's | 0 | 933 lines |
| egui | `egui_wgpu::CallbackTrait` drawing inside egui's render pass | shared | 0 | 1268 lines |
| qt | `QQuickRhiItem` scene-graph item | shared | 0 | 1168 lines |
| slint | `BorrowedOpenGLTextureBuilder` from inside the renderer's GL context | shared (GL only) | 0 | 1485 lines |
| slint-copy | `SharedPixelBuffer` → `Image::from_rgba8` | app's | 1 down | same app |
| tauri | wgpu surface + transparent `wry` webview overlay | app's | no shared pixels | 1573 lines |
| electron | WebGL2 canvas in a `BrowserWindow` | Chromium's | Chromium-internal | 847 lines |

The line counts are added source lines per integration, excluding lockfiles,
generated results and the shared harness.

## Findings

1. **The seam, not the frame rate, is what differs.** At 720p every stack holds
   60 Hz; a benchmark that only reported fps would have said "all equal" and
   missed every structural difference below.

2. **Four of seven configurations put a GPU frame into the UI with no CPU copy**:
   nsh, egui, qt, and slint's GL hand-off. Each needed a different mechanism —
   a shared surface handle, a render-pass callback, a scene-graph item, a
   borrowed texture created in the renderer's own context — which is the real
   finding: zero-copy integration is available on macOS for every one of these
   toolkits, but through four unrelated APIs, and each has a condition that is
   easy to get wrong (slint's texture must be created inside `RenderingSetup`,
   or it is silently sampled from the wrong context).

3. **Slint's zero-copy path is GL-only, and the fallback costs 17× the CPU.**
   The same application, same scene, same window: 0.36 ms and 0 readback in GL
   mode, 5.80 ms and 3.6 MB per frame in copy mode. That is the price of the
   pixel path a stack picks, not of the renderer.

4. **Electron's honest number is the canvas.** Its offscreen shared-texture path
   (`webPreferences.offscreen.useSharedTexture`) hands the main process a GPU
   handle, but compositing that handle into a window requires a native
   compositor — out of scope for a benchmark app, and not what a Tauri/Electron
   developer writes. What a developer writes is a canvas, and that is what was
   measured (847 lines, 0.06 ms CPU-side, Chromium's own copies invisible to the
   app).

5. **Tauri does not share pixels between its renderer and its webview.** The
   supported shape is a native renderer drawing under a transparent webview,
   which composite as two layers. It works, it is fast (0.26 ms), and its cost
   is that the header text and the 3D content are not in one surface — the
   reason `bench/tauri` draws the header in HTML and the scene in wgpu.

6. **Nothing here measures on-glass latency, and no run in this benchmark
   does.** The per-stack signals in the table are spread over a 100× range for
   reasons that have nothing to do with speed. On-glass latency needs a
   photodiode or a high-speed camera; it is the one number this method cannot
   produce, and the plan should not have implied it could.

## Where the method had to bend

Every deviation below is recorded in the run's `note` column, and the contract
was patched where the bend was general:

- **The 32 px header cannot sit above a 720-px viewport in a 720-px window.**
  Every app measured a 1280×720 viewport in a 1280×752 window.
- **"Grid at 12%"** is 12% alpha in five stacks and a pre-blended opaque colour
  in Slint (which cannot afford to disturb femtovg's cached blend state); the
  composite is identical because only the background lies behind the grid.
- **Run identifiers**: nsh writes UTC, the other stacks local time, so nsh's
  `20261130-112116` is the same evening as the others' `1912xx`.
- **`run-in-aqua.sh` had a launch race**: it polled the process table before
  LaunchServices had exec'd the app and could report an early exit for an app
  that was starting. Fixed; three stacks had worked around it in their own
  scripts.
- **wry instead of the `tauri` crate** for the Tauri stack: same layer, same
  composition path, far less scaffolding.

## Threats to validity

- One machine, one platform, one adapter. The Windows probe exists; no Windows
  apps do, so there is no second column.
- The macOS desktop was in use during the runs. Pacing was clean (0–1 intervals
  over 20 ms per run) and the probe was healthy, but a quiet machine would be
  cleaner.
- The apps are written by different agents against one written contract. The
  geometry and camera are fixed by the contract, and each app was checked
  visually; pixel-level identity was not enforced, and small differences
  (sRGB handling of the constants) exist.
- Fixed 60 Hz output: all stacks are vsync-bound, so this benchmark cannot
  separate renderer throughput either.

## Reproducing

```sh
bench/run-all.sh            # every stack serially, then the aggregate
bench/run-all.sh egui qt    # only those
python3 bench/aggregate.py  # tables from whatever is in bench/results/
```

Each stack has its own `run.sh` that builds, probes and measures; see
[`../../bench/README.md`](../../bench/README.md).
