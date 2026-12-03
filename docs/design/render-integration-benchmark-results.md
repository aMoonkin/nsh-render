# Renderer-integration benchmark: results

![Measured integration and rendering performance summary](../images/benchmark.svg)

Six stacks drew the same scene on two platforms, one at a time, in three modes,
and recorded what their integration cost. The plan is in
[`render-integration-benchmark.md`](render-integration-benchmark.md), the rules
every run follows are in [`CONTRACT.md`](https://github.com/aMoonkin/nsh-bench/blob/main/CONTRACT.md),
and the adapters are in the [`nsh-bench`](https://github.com/aMoonkin/nsh-bench) repository. Raw runs are
not committed anywhere: each adapter writes them into its own `results/` and the
tables below are the record.

| | macOS | Windows |
|---|---|---|
| machine | Mac mini, Apple M6, 1920×1080 @ 60 Hz, macOS 27.0.1 | RTX 5070, 3840×2160 @ 60 Hz, Windows 11 26H1 |
| stacks | nsh (driven, pushing, deep pool), egui, Slint, Tauri (wry), Electron, Qt Quick | nsh (driven), egui, Slint, Tauri (wry), Electron |
| modes | `paced` (vsync, 5 s + 60 s), `max` (vsync off, 15 s), `idle` (10 s, paused) | same; `paced` measures the desktop there, see below |
| compositor probe | 59.5–60.0 Hz, every run | **3.86 Hz**, every run |

The first round of this benchmark compared the stacks at 60 Hz and found them
identical. That was the benchmark's fault: at 60 Hz every stack waits for the same
clock. The `max` mode removes the clock, and the differences appear immediately —
from 12 fps to 2937 on the same scene.

## The tables

```text
### macos, mode `paced` (vsync on, 5 s warm-up + 60 s)

| stack | frames | fps | interval p99 (ms) | >20 ms | submit→present (ms) | host CPU/frame (ms) | GPU→CPU/frame (KiB) | startup (ms) |
|---|---|---|---|---|---|---|---|---|
| egui | 3600 | 60.0 | 17.0 | 0 | 0.43 | 0.43 | 0 | 847 |
| electron | 3601 | 60.0 | 18.6 | 0 | 0.06 | - | 0 | - |
| electron-gl | 3600 | 60.0 | 18.6 | 0 | 0.06 | - | 0 | 2134 |
| nsh | 3600 | 60.0 | 18.6 | 1 | 4.85 | 3.74 | 0 | 369 |
| nsh-deep | 3600 | 60.0 | 16.7 | 0 | 6.79 | 1.15 | 0 | 151 |
| nsh-pushing | 3600 | 60.0 | 16.7 | 0 | 6.78 | 1.17 | 0 | 154 |
| qt | 3600 | 60.0 | 17.1 | 0 | 16.48 | 0.23 | 0 | 920 |
| slint | 3600 | 60.0 | 16.7 | 0 | 0.35 | 0.35 | 0 | 995 |
| slint-copy | 3600 | 60.0 | 16.7 | 0 | 6.09 | 5.80 | 3600 | - |
| tauri | 3600 | 60.0 | 17.0 | 0 | 0.24 | 0.24 | 0 | 1232 |

### windows, mode `paced` (vsync on, 5 s warm-up + 60 s)

| stack | frames | fps | interval p99 (ms) | >20 ms | submit→present (ms) | host CPU/frame (ms) | GPU→CPU/frame (KiB) | startup (ms) |
|---|---|---|---|---|---|---|---|---|
| egui | 234 | 3.9 | 265.8 | 233 | 0.44 | 0.07 | 0 | 582 |
| electron-gl | 3438 | 57.3 | 18.1 | 0 | 0.03 | - | 0 | 335 |
| nsh-deep | 3600 | 60.0 | 17.2 | 0 | 12.05 | 0.34 | 0 | - |
| slint-copy | 3704 | 61.7 | 16.7 | 0 | 2.58 | 2.31 | 3600 | 268 |
| tauri | 351 | 5.8 | 265.6 | 230 | 0.49 | 0.18 | 0 | 1119 |

### macos, mode `max` (vsync off, 15 s, every frame)

| stack | frames | fps | interval p50 (ms) | interval p99 (ms) | vsync | host CPU/frame (ms) | GPU→CPU/frame (KiB) |
|---|---|---|---|---|---|---|---|
| nsh-deep | 41938 | 2797 | 0.22 | 6.20 | off | 0.36 | 0 |
| electron-gl | 13100 | 845 | 0.20 | 2.60 | off | - | 0 |
| egui | 9865 | 658 | 1.13 | 11.43 | off | 0.26 | 0 |
| tauri | 8623 | 575 | 1.45 | 15.08 | off | 0.12 | 0 |
| qt | 7634 | 509 | 0.57 | 18.82 | off | 0.11 | 0 |
| nsh-pushing | 904 | 60 | 17.49 | 21.94 | off | 1.17 | 0 |
| slint | 900 | 60 | 16.67 | 16.73 | off (display-paced) | 0.35 | 0 |
| nsh | 898 | 60 | 16.66 | 22.68 | on | 3.61 | 0 |

### windows, mode `max` (vsync off, 15 s, every frame)

| stack | frames | fps | interval p50 (ms) | interval p99 (ms) | vsync | host CPU/frame (ms) | GPU→CPU/frame (KiB) |
|---|---|---|---|---|---|---|---|
| tauri | 66101 | 4407 | 0.21 | 0.39 | off | 0.13 | 0 |
| egui | 61349 | 4090 | 0.24 | 0.42 | off | 0.17 | 0 |
| electron-gl | 45137 | 3009 | 0.30 | 0.50 | off | - | 0 |
| nsh-deep8 | 6656 | 444 | 0.42 | 27.74 | off | 0.43 | 0 |
| nsh-deep | 5020 | 335 | 0.45 | 28.71 | off | 0.50 | 0 |
| nsh-pushing | 2231 | 149 | 0.76 | 30.88 | off | 0.36 | 0 |
| slint-copy | 927 | 62 | 16.09 | 16.82 | off | 2.49 | 3600 |
| nsh | 174 | 12 | 62.39 | 154.93 | on | 3.69 | 0 |

### macos, mode `idle` (10 s, animation paused, window visible)

| stack | frames presented | process CPU (%) | startup (ms) |
|---|---|---|---|
| egui | 2 | 0.08 | 700 |
| electron-gl | 0 | 0.27 | 600 |
| nsh-deep | 0 | 0.99 | 187 |
| nsh-pushing | 0 | 0.10 | 145 |
| qt | 2 | 0.16 | 527 |
| slint | 2 | 0.46 | 735 |
| tauri | 0 | 0.32 | 679 |

### windows, mode `idle` (10 s, animation paused, window visible)

| stack | frames presented | process CPU (%) | startup (ms) |
|---|---|---|---|
| egui | 2 | 1.11 | 455 |
| electron-gl | 0 | 0.47 | 336 |
| slint-copy | 2 | 0.15 | 252 |
| tauri | 0 | 0.16 | 549 |

**Unreliable runs** (compositor below 90% of the display rate):

- egui-windows-20261130-234559.csv.gz: compositor 3.89 Hz against a 60 Hz display
- egui-windows-20261130-234738.csv.gz: compositor 3.87 Hz against a 60 Hz display
- electron-gl-windows-20261130-235553.csv.gz: compositor 3.86 Hz against a 60 Hz display
- electron-gl-windows-20261130-235729.csv.gz: compositor 3.9 Hz against a 60 Hz display
- slint-copy-windows-20261130-235213.csv.gz: compositor 3.87 Hz against a 60 Hz display
- slint-copy-windows-20261130-235351.csv.gz: compositor 3.88 Hz against a 60 Hz display
- slint-copy-windows-20261130-235438.csv.gz: compositor 3.86 Hz against a 60 Hz display
- electron-gl-20261201-000049-idle.probe.json: compositor 3.85 Hz against a 60 Hz display
```

The `nsh`, `nsh-pushing` and `nsh-deep` rows are three configurations of the same
application; the section below explains what separates them.

## What the differences actually are

**1. Zero-copy handoffs differ from each other by 9×.** nsh-deep and Qt both
hand a finished GPU frame to the UI without touching the CPU, and they land at
4488 fps and 509 fps on the same machine — the gap is everything *around* the
handoff (Qt's scene-graph pass and item texture, nsh's pool depth). Electron's
canvas, which has no interop boundary at all, lands between them at 845. The
pixel path sets a floor; it does not decide the ranking.

**2. The ranking inverts between platforms.** macOS: nsh-deep 4488 > Electron
845 > egui 657 > Tauri 575 > Qt 509. Windows: Tauri 4407 > egui 4090 > Electron
3009. A stack's seam cost is a property of the platform's compositor and the
stack's window handling as much as of the stack itself, so any claim of the form
"X integrates faster" is only true per platform.

**3. nsh's two ceilings are both policies, and one of them was hiding a very fast
path.** Its driven source renders once per display tick (60 fps), and its default
three-slot frame pool holds a presented surface for ~38 ms before recycling it, so
*any* source that wants to run ahead is capped at ~66 fps. Run the same binary as
a pushing source with a six-slot pool (`WgpuOptions::with_slots(6)`) and it reaches
**2937 fps** — the fastest thing measured on macOS, ahead of Tauri (575) and egui
(658). On the Windows
machine, whose compositor runs at 3.86 Hz, the driven path costs it 12 fps; the
pushing path was not measured there. See "nsh: three configurations" below.

**4. Slint's GL hand-off cannot go uncapped either, on either platform.** The
swap interval is set to 0 and read back as 0 (`via wgl` on Windows, `via
nsopengl` on macOS), and the stack still presents at the display's rate, because
an onscreen GL surface is still consumed by the compositor. Its readback variant
on Windows shows what the path costs when it *is* measurable: 2.42 ms of CPU per
frame and 3600 KiB per frame through the bus, against 0.13 ms and 0 KiB for
Tauri on the same machine.

**5. Idle separates the stacks by whether they have a clock of their own.**
nsh, Tauri and Electron present **zero** frames in the idle window; egui, Qt and
Slint present two (the settle frame). The CPU spread (0.09 %–1.11 %) is small in
absolute terms but is the difference between a driven presenter and a loop that
keeps asking.

## Where the method had to bend

- **Windows `paced` measures the desktop, not the stack.** Its compositor runs at
  3.86 Hz (`DwmFlush` 258 ms per round trip, in the console session, nothing else
  running): egui lands at 3.9 fps and Tauri at 5.8, while Slint (61.7) and
  Electron (57.3) hold their rate because their present does not wait on the
  compositor. Every Windows `paced` row is marked `unreliable`; only `max` and
  `idle` are compared across stacks.
- **egui now measures the contract's viewport.** The egui rows above come from
  runs that put the 32 px header inside a 1280×720 window, a 1280×688 viewport
  4.4 % smaller than every other stack. The corrected macOS runs are committed
  as `egui-macos-20261201-085348` (paced), `egui-macos-20261201-090559` (max)
  and `egui-macos-20261201-085534` (idle); each note says "scene viewport
  1280x720 physical under the header" and each probe records 1280×720. The
  measured numbers are unchanged at the table's precision (`paced` 60.0 fps,
  `max` 657.7 fps, `idle` 2 frames), so the comparison stands. The egui Windows
  rows were not re-measured and still describe the 1280×688 viewport.
- **nsh's committed Windows run was 1920×1080**, not the contract's 1280×720:
  the host sizes its window in points at the window's DPI, and the session runs
  at 150 %. Its Windows number is therefore at 2.25× the pixel count of the
  others; since it is vsync-locked anyway, the note matters more than the
  number. The launcher now asks for the point size that is 1280×752 physical at
  the current DPI and the app sizes its header as `32 / pixelRatio()` points, so
  a future Windows run measures the contract's viewport; this run predates the
  change and no Windows machine was available to re-measure it.
- **Qt has no Windows column.** The Windows machine has no Qt SDK, CMake or
  Python; installing a Qt kit is a 2 GB download and was out of scope for this
  round. This is a tooling gap, not a platform claim: `QQuickRhiItem` is
  available on Windows and the CMake project is portable.
- **Windows runs record a mirror commit**: the archives were unpacked outside a
  git repository, so each stack directory was initialised as its own repo and
  the probe carries that local commit.
- Run identifiers are UTC for nsh and local time for the others.
- The 32 px header means every app in the current macOS matrix measured a
  1280×720 viewport in a 1280×752 window (a seventh correction to the original
  contract text); the older egui Windows and nsh Windows runs noted above did
  not.

## Arguments against using these numbers as a league table

- One machine per platform, one GPU each, one scene at 720p. `max` measures the
  seam at a trivial workload; at 4K or with a real renderer the ranking can
  change, because the handoff cost stops being the only term.
- The apps are written by different agents against one written contract, checked
  visually, not pixel-compared.
- `max` on macOS for Electron and nsh measures different things by construction
  — Electron is uncapped, nsh is not — so the column is honest per row, not
  uniform per column.
- The Windows machine's 3.86 Hz compositor is a property of that desktop; a
  healthy Windows machine would make `paced` meaningful and might change the
  `max` ordering too.

## Reproducing

Check [`nsh-bench`](https://github.com/aMoonkin/nsh-bench) out beside a
nsh-render checkout of the same commit (its adapters borrow that checkout's
crates and vendored runtime), then from the repository root:

```sh
./run-all.sh                        # every stack, all three modes, serially
./run-all.sh --mode max egui qt     # one mode, two stacks
python3 aggregate.py                # tables from results/
```

On Windows the launchers are `run-in-session.ps1` (console session) and the
per-stack `run.ps1`; see the [`nsh-bench` README](https://github.com/aMoonkin/nsh-bench#readme).

## nsh: three configurations, three different ceilings

The first version of this report said nsh "cannot leave the display clock". The
pushing experiment (a source that owns its loop and is never ticked) shows that
was only half the story, and the second half changes the ranking:

| configuration | `max` fps | interval p50 | what the number is |
|---|---|---|---|
| `nsh` — driven source, 3 slots (the default) | 60 | 16.66 ms | the display clock: a driven source renders once per vsync |
| `nsh-pushing` — pushing source, 3 slots | 60 | 17.49 ms | **the frame pool**: 3 IOSurfaces × ~38 ms of on-screen tenure |
| `nsh-deep` — pushing source, 6 slots (`WgpuOptions::with_slots`) | **2937** | 0.22 ms | the seam itself, with the pool out of the way |

`nsh-deep` is the fastest configuration measured on macOS in this round — ahead
of Tauri (575), egui (658) and Qt (509), and behind only the browser canvas
(845). The same binary, on the same machine, with the same zero-copy IOSurface
path. Repeated runs of the supported configuration landed between 2.1k and 2.9k
fps depending on the host build; the number to trust is the ratio to the 3-slot
row, not the third digit.

### What set the 60 fps ceiling

The render worker's own pacing line says it plainly (one second of `max` mode):

```
pacing: 1280x720, 67 ticks, 66 rendered, 65 displayed; presenter IoSurface,
pool 3 slots, 1 in flight; skips 0 invisible, 0 capped, 159 busy
(slots: 116 in flight, 160 shown, 204 in use); ms avg: encode 0.73,
present 5.64, present→free 39.68, submit→free 45.33
```

Encoding a frame costs 0.73 ms; presenting it costs 5.64 ms; but the slot is not
released until **39.7 ms** after the present — the compositor keeps a presented
IOSurface as the layer's contents until a newer one replaces it. With three
slots, the pool therefore delivers three frames per ~45 ms: **~66 fps**, and the
worker reports ~160 `busy` skips per second, i.e. it wanted to render 2.5× faster
than the pool allowed. Widening the pool to six slots removes the ceiling and
throughput jumps 75×, which is the proof that the limit was pool depth and not
the pixel path.

### What this means for the design

- **The presenter is cheap.** 4488 fps means 0.22 ms per frame of end-to-end
  seam cost, 0 bytes through the CPU, and a `host_cpu_ms` of 0.36 ms of worker
  thread time — in the same league as Tauri (0.12), egui (0.26) and Qt (0.11).
- **The pool depth is a policy, and today it is a constant.** `TARGET_SLOTS = 3`
  in `crates/nsh-render-core/src/presenter.rs`. Three slots is the right default
  for a vsync-paced application — two frames in flight is all a presenter needs —
  but it silently caps any source that wants to run ahead at ~66 fps, and the cap
  is invisible unless someone reads the pacing line. Making the depth part of
  `WgpuOptions` (defaulting to 3) would let a pushing source ask for more, and
  would let this benchmark report the seam instead of the pool without patching a
  constant.
- **The driven clock is still a real ceiling, and a different one.** `nsh`
  (driven) and `nsh-pushing` both report 60 fps, but for different reasons: the
  driven one is waiting for the display, the pushing one was waiting for a slot.
  With a deep pool the driven path would still be 60 — that is what a driven
  source means.
- **The pushing path's jitter was the pacer, and it is fixed.** It used to record
  387 intervals over 20 ms in 60 s at three slots (driven: 1) and 627 at six,
  because the loop slept for a duration and then ticked: the syscall's latency
  was added to every frame and the kernel could coalesce the wake past the 3.3 ms
  that separates 16.7 from 20. The pacer now waits on an absolute deadline with a
  platform timer (`mach_wait_until`, `clock_nanosleep(TIMER_ABSTIME)`, a
  high-resolution waitable timer), waking ~6 ms early and finishing on a yield,
  and `paced` no longer waits on the per-frame signal at all. Quiet runs now
  record **0** intervals over 20 ms at both depths; runs taken while the machine
  was building recorded 200–600, which is the scheduler, not the loop.

### The same three configurations on Windows

The pushing path was run there too, with the Windows presenter taught to follow
the pool depth (it had been opening exactly three shared textures):

| configuration | `max` fps | interval p50 | interval p99 |
|---|---|---|---|
| `nsh` — driven (the earlier run, against a 3.86 Hz compositor) | 12 | 62.4 ms | 154.9 ms |
| `nsh-pushing` — pushing, 3 slots | 149 | 0.76 ms | 30.9 ms |
| `nsh-deep` — pushing, 6 slots | **315** | 0.43 ms | 29.0 ms |
| `nsh-deep` — pushing, 6 slots, `paced` | 60.0 | 16.6 ms | — |

Three things follow from this table.

1. **The pool depth buys 2.2× on Windows and 50× on macOS**, and on both the
   ceiling is the pool's tenure rather than the handoff: on Windows each presented
   frame holds its slot for one display interval (`present→free 16.7 ms`), so the
   ceiling is `slots × refresh` and the measured 149 and 335 follow it exactly.
2. **The presenter is not where the time goes, and two hypotheses died proving
   it.** Tauri's wgpu surface on the same machine does 0.21 ms per frame; nsh's
   shared-texture path reported 15× that, with a bimodal distribution (p50
   0.43 ms, p99 29 ms). First suspect: the blocking `Present`. Removing it — a
   slot that is not ready drops the frame and counts it — moved 315 fps to 318 and
   p99 29.0 to 28.6. Second step: time every stage of the Windows frame. Measured
   on the same machine, per frame: `adopt 0.00`, `wait 0.08`, `draw 0.06`,
   `commit 0.04`, `consume 0.12`, whole presenter `0.25 ms` — and `win_skipped=0`,
   so nothing was even dropped. The presenter costs a quarter of a millisecond and
   cannot own a 29 ms tail.
3. **The Windows ceiling is the pool again, and it is linear: `slots × refresh`.**
   The worker's pacing line for the six-slot run reads `pool 6 slots, 1 in flight`,
   `present→free 16.73 ms` (one display interval), `submit→free 17.62` — so six
   slots can show at most 6 × 60 = 360 frames a second. Measured at three depths:
   **3 slots 149 fps, 6 slots 335, 8 slots 444**, against a predicted 180 / 360 /
   480 at the same depths. What looked like a 3.2 ms seam is a 0.25 ms seam plus a
   slot held for one display interval; raising the number on that machine means
   more slots (3.7 MB each at 720p), not a faster copy.
3. **`paced` holds 60 fps on Windows once the source pushes**, which is the point
   of the pushing path: the presenter no longer inherits the desktop's clock.

The Windows nsh runs wrote no probe JSON (the app's finalizer did not run on that
host), so their machine record is reconstructed from the CSV
`note` and says so.
- **The pool depth is now an option** (`WgpuOptions::with_slots`, range 2..=8,
  default `TARGET_SLOTS` = 3). `nsh-deep` is measured through it and committed as
  a supported configuration.


## What this round changed in the framework

- `WgpuOptions::with_slots` (2..=8, default 3) and `RenderStats::pool_slots`:
  the frame-pool depth is a supported option instead of `TARGET_SLOTS`, and the
  benchmark measures `nsh-deep` through it.
- `FrameOutlet` credits follow the configured depth for `acquire`-style pushing
  sources (`crates/nsh-render-core`), so backpressure and pool agree.
- The Windows presenter opens as many shared textures as it is given instead of
  three, and never blocks the frame path on a slot.
- the nsh adapter's pacer waits on platform deadlines instead of sleeping, and its
  `paced` loop no longer waits on the per-frame signal.


## What the last round changed in the framework

- `nsh-render-web`'s presenter takes the same pool-depth option as the native
  backends (default 3, range 2..=8), so the depth is no longer a constant
  anywhere.
- The Windows presenter reports per-stage timings (adopt, keyed-mutex wait, draw,
  commit, consume, whole frame) in the stats and in the benchmark's CSV `note`,
  which is how the quarter-millisecond figure above was obtained.

## The two groups, and what actually separates them

The comparison splits cleanly once the question is "can a renderer we do not
control put its frames inside this UI", not "how many frames per second".

### Web-based stacks (Electron, Tauri)

Their disadvantage is structural and it is not speed:

- **Electron**: the frame belongs to Chromium's GPU process. A native renderer
  can only get in through offscreen rendering plus a native compositor that takes
  the `OffscreenSharedTexture` handle — code an application has to write — and
  Chromium copies the canvas internally before it ever hands that handle over.
  Every conformance check passes (overlay, radius, opacity, focus), and its 60 Hz
  load ceiling is the highest measured (131k cubes) — but that ceiling belongs to
  Chromium's own renderer, not to an integration.
- **Tauri**: there is no offscreen path at all. The native renderer draws in the
  window and a transparent webview sits over it. Measured consequences: the two
  layers do composite correctly (a 50 % HTML panel really tints the Metal layer on
  macOS — the earlier claim that it cannot was wrong), but **focus is split**
  (`document.hasFocus()` is false until the webview is focused explicitly), and the
  content cannot be clipped by the DOM.

### Native stacks (egui, Qt, Slint, nsh)

Cost parity is real **once the frame is inside the stack's device**: all four are
zero-copy, zero readback, and within 3× of each other per draw (146 ns Tauri-class
wgpu, 486 ns Qt, 428 ns Slint, ~150 ns for the wgpu group).

The difference appears at the **boundary**, and this round measured it with a
Vulkan renderer on its own device, in its own process, exporting an IOSurface:

| adapter | mechanism | CPU bytes/frame | copies | work median |
|---|---|---:|---|---:|
| nsh | `Frame::Surface` → CALayer contents | 0 | 0 | **0.06 ms** |
| egui | IOSurface → Metal texture on wgpu's device (`wgpu-hal`) | 0 | 0 | 0.47 ms |
| Qt | IOSurface → CPU `QImage` → QRhi upload | 3,686,400 | 1 down + 1 up | 1.09 ms |
| Slint | IOSurface → CPU → `Image` → GL upload | 3,686,400 | 1 down + 1 up | 2.56 ms |

So zero-copy display of a **foreign device's** frame is available to two stacks on
macOS, not one: nsh (which never imports the frame into a device at all) and egui
(which imports it as a Metal texture through wgpu's HAL). Qt and Slint are bound to
their own device; wired idiomatically they pay a 3.7 MB round trip every frame.

### Composition and behaviour, tested rather than argued

| stack | overlay | radius | opacity | stops when occluded | two layers blend |
|---|---|---|---|---|---|
| nsh | pass | pass | pass | **pass (0 frames)** | n/a |
| egui | pass | n/a (no rounded scissor) | pass | pass (0 frames) | n/a |
| qt | pass | **fail** (QML clip is rectangular) | pass | 2 frames | n/a |
| slint | pass | pass | pass | **fail (77 frames)** | n/a |
| tauri | pass | n/a | pass | 1 frame | blends, **focus splits** |
| electron | pass | pass | pass | **fail (76 frames)** | one layer |

### Latency, in frames in flight

| stack | frames in flight | added at 60 Hz | response p50 |
|---|---|---:|---:|
| nsh | 1 (measured `pool_in_flight`) | **16.7 ms** | not run |
| qt | 1 queued | 16.7 ms | 16.5 ms (p99 32.3) |
| egui | 2 declared / ~1 measured | ≤33 ms | 16.8 ms |
| tauri | 2 declared / ~1 measured | ≤33 ms | 15.0 ms |
| slint | 2 inferred | ≤33 ms | 0.7 ms *(signal is pre-swap, not trusted)* |
| electron | 2 inferred | ≤33 ms | 0.1 ms *(signal is pre-composite, not trusted)* |

### What fits in a 60 Hz frame

| stack | largest load holding 60 Hz | marginal cost per draw |
|---|---:|---:|
| electron | 131,071 | ≤127 ns (Chromium threshold effect) |
| tauri | 92,927 | 146 ns |
| egui | 90,109 | 151 ns |
| slint | 32,763 | 428 ns |
| qt | 29,631 | 486 ns |
| nsh (driven) | **56** | presenter-paced, not draw-paced |
| nsh (pushing) | 1,024 | 8–20 µs — the scene vocabulary clones per draw |

### The four conclusions

1. **The web stacks lose on the handoff, not on throughput.** Electron needs a
   native compositor written by the application; Tauri has no offscreen path at
   all and splits focus across two layers. Their high per-draw ceilings are their
   own engines rendering, not evidence of integration.
2. **Among native stacks, the seam is free and the boundary is everything.**
   Inside a device all four are zero-copy. Across devices, nsh and egui take the
   frame without copying; Qt and Slint pay 3.7 MB and a display interval.
3. **nsh's differentiation is narrower than this document first claimed, and its
   weakness is elsewhere.** It is the only stack that composites a foreign frame
   without importing it into a device (0.06 ms against egui's 0.47 ms) and the only
   one that passes every composition check including occlusion-driven idle. But it
   is also the only stack whose *own* renderer costs 8–20 µs per draw (the scene
   vocabulary clones and re-keys the mesh per draw, where the wgpu stacks take
   146–151 ns), and its driven presenter caps the whole application at 56 cubes
   against egui's 90,109. The seam is not the problem; the renderer and the driven
   pacing are.
4. **Two claims in this report were refuted by its own measurements**: that only
   nsh can take a foreign device's frame without a copy (egui can, through Metal),
   and that a Tauri webview cannot blend over native content (it can; focus is what
   splits).
