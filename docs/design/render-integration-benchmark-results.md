# Renderer-integration benchmark: results

Six stacks drew the same scene on two platforms, one at a time, in three modes,
and recorded what their integration cost. The plan is in
[`render-integration-benchmark.md`](render-integration-benchmark.md), the rules
every run follows are in [`../../bench/CONTRACT.md`](../../bench/CONTRACT.md),
and the raw runs are in `bench/results/`.

| | macOS | Windows |
|---|---|---|
| machine | Mac mini, Apple M6, 1920×1080 @ 60 Hz, macOS 27.0.1 | RTX 5070, 3840×2160 @ 60 Hz, Windows 11 26H1 |
| stacks | nsh, egui, Slint, Tauri (wry), Electron, Qt Quick | nsh, egui, Slint, Tauri (wry), Electron; Qt not attempted (no Qt SDK, see below) |
| modes | `paced` (vsync, 5 s + 60 s), `max` (vsync off, 15 s), `idle` (10 s, paused) | same; `paced` is unusable on this machine, see below |
| compositor probe | 59.5–60.0 Hz, every run | **3.86 Hz**, every run |

The first round of this benchmark compared the stacks at 60 Hz and found them
identical. That was the benchmark's fault, not the stacks': at 60 Hz every stack
is waiting for the same clock. The `max` mode removes the clock, and the
differences appear immediately — 27× on macOS, 370× on Windows.

## Throughput with the clock removed (`max`)

### macOS

| stack | frames in 15 s | fps | interval p50 (ms) | interval p99 (ms) | vsync | host CPU/frame (ms) |
|---|---|---|---|---|---|---|
| electron-gl | 13116 | **862** | 0.20 | 2.60 | off | - |
| qt | 9708 | **648** | 0.61 | 13.65 | off | 0.10 |
| egui | 9035 | **602** | 1.03 | 19.52 | off | 0.26 |
| tauri | 8113 | **541** | 1.43 | 17.16 | off | 0.12 |
| slint | 900 | 60 | 16.67 | 16.71 | off | 0.36 |
| nsh | 898 | 60 | 16.66 | 22.68 | on | 3.61 |

### Windows

| stack | frames in 15 s | fps | interval p50 (ms) | interval p99 (ms) | vsync | host CPU/frame (ms) |
|---|---|---|---|---|---|---|
| tauri | 66131 | **4409** | 0.21 | 0.39 | off | 0.13 |
| egui | 60916 | **4061** | 0.24 | 0.47 | off | 0.17 |
| electron-gl | 44728 | **2982** | 0.30 | 0.50 | off | - |
| slint-copy | 925 | 62 | 16.13 | 16.82 | off | 2.42 |
| nsh | 174 | 12 | 62.39 | 154.93 | on | 3.69 |

## What a viewport costs while nothing happens (`idle`)

| stack | macOS frames / CPU | Windows frames / CPU |
|---|---|---|
| nsh | 0 / 0.99% | not measured |
| tauri | 0 / 0.29% | 0 / 0.16% |
| electron-gl | 0 / 0.25% | not measured |
| egui | 2 / 0.09% | 2 / 1.11% |
| qt | 2 / 0.18% | - |
| slint | 2 / 0.48% | - |

## Startup, process start to first presented frame

0.19 s (nsh) to 1.5 s (Slint) on macOS; 0.46–0.55 s on Windows. The spread is
mostly process model: nsh's host is a small native binary, Qt loads a scene
graph, Electron starts Chromium, Slint resolves its GL context and compiles UI.

## What the differences actually are

**1. "Zero copy" is not the same as "fastest".** On macOS Electron's canvas is
the fastest thing measured (862 fps), and it is the *least* shared path in the
table: the renderer is Chromium's own, the pixels never leave it, and there is
no interop boundary at all. The four zero-copy handoffs (nsh, egui, Qt, Slint)
land between 60 and 648 fps, and their ordering is set by what the toolkit does
*around* the handoff — Qt's scene graph costs a pass, egui's callback costs a
pass, Tauri's surface costs a present. Copying pixels is expensive; that does
not make every copy-free design fast, and it does not make every fast design
copy-free.

**2. The ranking inverts between platforms.** On macOS: Electron 862 > Qt 648 >
egui 602 > Tauri 541. On Windows: Tauri 4409 > egui 4061 > Electron 2982. A
stack's seam cost is a property of the platform's compositor and the stack's
window handling, not of the stack. Any claim of the form "X integrates faster"
is only true per platform.

**3. nsh is the only stack that cannot leave the display's clock.** Its
presenter ticks on the platform's display signal (`CADisplayLink` on macOS,
`DwmFlush` on Windows), so `max` mode is a second `paced` measurement, on both
platforms, and the CSV says so (`vsync=on`, `max_limited=vsync`). On the Windows
machine, whose desktop compositor runs at 3.86 Hz, that costs it **12 fps**
against 4,409 for Tauri — the same design that guarantees no tearing and no
wasted frames turns into a 370× gap on a machine with a slow compositor. That is
the single largest architectural finding here, and it is about the presenter's
pacing model, not about pixels.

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

- **Windows `paced` is unusable on this machine.** Its desktop compositor runs
  at 3.86 Hz (`DwmFlush` 258 ms per round trip, measured in the console session,
  with nothing else running). egui's `paced` run on Windows measured **3.89 fps**
  — the app was waiting for the compositor, not for its own frame. Every Windows
  `paced` run is marked `unreliable`; the Windows column reports `max` and
  `idle`, which do not depend on the compositor.
- **nsh's Windows run was 1920×1080**, not the contract's 1280×720 (the app's
  window sizing on Windows is in points, and the session runs at 150 %). Its
  Windows number is therefore at 2.25× the pixel count of the others; since it
  is vsync-locked anyway, the note matters more than the number.
- **Qt has no Windows column.** The Windows machine has no Qt SDK, CMake or
  Python; installing a Qt kit is a 2 GB download and was out of scope for this
  round. This is a tooling gap, not a platform claim: `QQuickRhiItem` is
  available on Windows and the CMake project is portable.
- **Windows runs record a mirror commit**: the archives were unpacked outside a
  git repository, so each stack directory was initialised as its own repo and
  the probe carries that local commit.
- Run identifiers are UTC for nsh and local time for the others.
- The 32 px header means every app measured a 1280×720 viewport in a 1280×752
  window (a seventh correction to the original contract text).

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

```sh
bench/run-all.sh                    # every stack, all three modes, serially
bench/run-all.sh --mode max egui qt # one mode, two stacks
python3 bench/aggregate.py          # tables from bench/results/
```

On Windows the launchers are `bench/run-in-session.ps1` (console session) and the
per-stack `run.ps1`; see [`../../bench/README.md`](../../bench/README.md).

## So is nsh the slowest?

No, and the table cannot say either way — but it does say something specific
about the presenter, and the honest answer is uncomfortable.

**What the `max` column cannot say.** nsh does not present on the display
signal — it presents a frame the moment one is delivered
(`gated_frame_sink` → `present` in `crates/nsh-render-macos/src/host.rs`,
`composed.present` on Windows). What follows the signal is the **clock that
drives a *driven* source**: one `CADisplayLink` per view, one `DwmFlush` thread
per domain, calling `Renderer::tick` and nothing else. The benchmark's nsh app
registers a driven scene, so its frame *production* is vsync-locked: `max` mode
is a second `paced` measurement for that stack, 60 fps on macOS, and 12 fps on
the Windows machine because there the tick is `DwmFlush`, which runs at 3.86 Hz
on that desktop. The 12 is a
property of the desktop, not of the presenter's frame cost. Every stack's `max`
row answers "how many frames per second can this seam carry"; nsh's row answers
"how often does this machine's compositor tick". They sit in one table because
the contract makes the limitation visible (`vsync=on`, `max_limited=vsync`),
not because they are the same measurement.

**What is comparable.** Zero bytes crossing to the CPU on both platforms, zero
frames presented while idle, and the fastest startup in the set (193 ms against
500–2100 ms). On those three, nsh is at or ahead of every toolkit.

**What the table gets wrong about nsh, in nsh's favour.** The `host CPU/frame`
column is *not* CPU for this stack. `frameStats.presentMs` is defined in
`crates/nsh-render-core/src/stats.rs` as "average time from submit until the
presenter returned" — wall time, which on a vsync-paced path includes waiting
for the display signal. Its 3.6–3.7 ms therefore says the presenter's round trip
takes about that long, not that it burns that much CPU. The other stacks report
thread CPU. The two must not be subtracted from each other, and this report does
not.

**What the table gets right, and it matters.** nsh cannot be measured by the
method that measures everyone else. A stack whose present is welded to the
display clock has no uncapped mode, so its seam cost is invisible exactly where
the interesting comparison happens — and on a machine whose compositor is slow
or stalled, the presenter inherits that stall instead of degrading gracefully.
Both are fixable (a real per-frame thread-CPU timer in the presenter; a present
path that can queue ahead of the display signal), and until they are fixed, any
claim that nsh "integrates faster" or "integrates slower" is unfalsifiable.

## The three changes that would make nsh comparable

1. **Instrument the presenter in CPU time.** `present_ms` is a wall-clock round
   trip; a thread-CPU sample on the presenting thread would let this table
   compare like with like, and it is a few lines in `stats.rs`'s producer.
2. **Let the presenter get ahead of the display.** Rendering into the pool and
   presenting the newest completed frame on the display signal (instead of
   blocking on it) would give the stack a real `max` number and remove the
   12 fps-on-a-slow-compositor failure mode.
3. **Then re-run this benchmark.** The two numbers above decide whether the
   seam is as cheap as its zero-copy path suggests, or whether the presenter is
   paying for its simplicity.

## Why the driven clock exists, and what it costs

A frame source is one of two kinds. A **pushing** source owns its loop: a worker
thread renders at its own pace and hands frames over. A **driven** source renders
on demand, so somebody has to ask it — that is `Renderer::tick`, and the host is
the one asking.

The host asks on the display signal for three reasons, all visible in
`crates/nsh-render-macos/src/clock.rs` and `crates/nsh-render-windows/src/clock.rs`:

1. **Alignment with composition.** Asking once per vsync is the only cadence that
   produces neither wasted frames nor late ones, and it is the cadence the screen
   already keeps.
2. **One tick per source, not per view.** Every view of a source fires its own
   link; the logical clock de-duplicates them into a single tick fanned out to
   the source's workers, so four viewports cost one tick, not four.
3. **Idle must be free.** The link is armed only while the view shows, and the
   Windows clock stops after 500 ms without a draw. That is why nsh presents
   **zero** frames with the animation paused — the win this table shows at the
   other end of the same design.

The cost is exactly what the `max` column makes visible: a driven source cannot
run ahead of the display, so its seam cost is unmeasurable with the method every
other stack is measured with. And on a desktop whose compositor is slow, the
clock slows with it: on the Windows machine, `DwmFlush` at 3.86 Hz means 12 fps
of *production*, not 12 fps of presentation.

A pushing source is not ticked at all — `clock.rs` arms no link for one — so nsh
can be measured in `max` mode today by writing the benchmark source as pushing
(own loop thread, `render` + deliver per iteration) instead of driven. That is a
benchmark change, not a framework change, and it is the next thing to run.
