# Phase 1 Implementation Plan (v0.2)

Status: **completed** (landed on `phase-1/dcc-foundation`; verified with `scripts/verify.sh` 22/22, `soak -- --ignored`, `golden`, and all wgpu parity/throughput/regression suites).

This document records the engineering specification executed for **Phase 1** of
[docs/roadmap.md](../roadmap.md): closing the gaps in the built-in DCC
rendering foundation without modifying upstream `vendor/nsh`.

## Goals & Hard Invariants

Every work package (WP) in Phase 1 must preserve all workspace invariants
enforced by `scripts/verify.sh`:

1. **No upstream `vendor/nsh` edits.** `vendor/nsh` is strictly read-only.
   Upstream-blocked items (Web Route C zero-copy canvas, Windows per-view
   visibility, Windows per-window DPI in `Placement`) remain deferred to
   Phase 3.
2. **Dependency direction & layer isolation (`scripts/verify.sh`):**
   - `nsh-render-core` depends ONLY on `serde_json`.
   - `nsh-render-runtime` and `nsh-render-scene` each depend ONLY on
     `nsh-render-core` and never on each other (I2).
   - `nsh-render-component`, `nsh-render-macos`, `nsh-render-windows`, and
     `nsh-render-web --no-default-features` depend only on `nsh-render-core`
     (and component), NEVER on runtime, scene, or any backend (I3).
   - `crates/nsh-render-core/src/**/*.rs` code identifiers (outside comments
     and strings) NEVER contain `Scene`, `DrawId`, `Mesh`, `Material`,
     `Shading`, or `PickResult` (I6).
   - `cargo check -p nsh-render --no-default-features` pulls zero runtime,
     scene, wgpu, or cpu crates (I7).
   - No application crate carries the test-only `readback-frames` feature.
3. **Verification gate per WP:** Every WP must pass `scripts/verify.sh`
   (or `scripts/verify.sh --quick` plus Windows/wasm cross-checks) with zero
   clippy warnings (`-D warnings`), zero rustdoc warnings, and green tests
   before moving to the next WP.

---

## Work Packages

### WP1 — Built-in Scene Throughput & Geometry Handles (Roadmap Item 15, part 1)

**Problem:** The six-stack benchmark measured `8–20 µs` per draw in
`nsh-render-scene` / `nsh-render-scene-wgpu` (1,024 cubes at 60 Hz pushing vs
90,109 in egui at `151 ns`/draw). Root causes verified in code:
- `SceneRenderer::prepare` calls `mesh_key(mesh)` every draw every frame,
  SipHashing every float of `positions`, `normals`, and `indices` (O(V+I)).
- `Lines` is not `Arc`-backed (`Frame::draw_lines` deep-clones `Vec`), and
  `build_lines` creates/destroys a new GPU vertex buffer every draw every frame.
- Per-draw uniforms use a dynamic-offset UBO padded to 256 B on Metal, allocate
  a fresh `Vec::with_capacity(96)` per draw, and issue 1-instance draws with
  unconditional `set_pipeline`, `set_bind_group`, `set_vertex_buffer`, and
  `set_index_buffer` on every draw.

**Scope & Files:**
- `crates/nsh-render-scene/src/lib.rs`
- `crates/nsh-render-scene-wgpu/src/{lib.rs,neutral.wgsl}`
- `crates/nsh-render-wgpu/src/neutral.rs`
- `crates/nsh-render-cpu/src/raster.rs` (ensure full API & parity compatibility)

**Design:**
1. **O(1) stable geometry identity (`nsh-render-scene`):**
   - Assign an internal monotonic `u64` ID inside `MeshData` (`Mesh::id(&self) -> u64`)
     at `Mesh::new` construction. Keep existing `Mesh` constructors and methods
     fully backward-compatible.
   - Give `Lines` an optional/shared handle or cached identity (`Lines::id` /
     `Arc`-backed retained `LineSet` or content-versioned cache) while preserving
     existing `Lines { pub positions: Vec<[f32; 3]> }` compatibility (add a
     retained `Arc`-backed `LinesHandle` or helper method if `pub positions`
     prevents direct `Arc` swap, or cache unchanged `Lines` buffers safely).
   - Add `Frame::clear_for_reuse(&mut self)` (or `reset`) so `NeutralScene`
     reuses one `SceneFrame` allocation across frames instead of allocating new
     `Vec`s every tick.
   - Add `Frame::draw_instanced(&mut self, mesh: &Mesh, material: &Material, models: &[[[f32; 4]; 4]]) -> std::ops::Range<DrawId>`
     (or dense `DrawId` range) alongside `Frame::draw`, preserving dense
     sequential `DrawId(0..N)` numbering.
2. **Storage-buffer per-draw data & contiguous instanced batching (`nsh-render-scene-wgpu`, `neutral.wgsl`):**
   - Replace dynamic-offset `@group(1) @binding(0) var<uniform> per_draw: PerDraw`
     with a flat read-only storage buffer `@group(1) @binding(0) var<storage, read> draws: array<PerDraw>;`
     indexed by `@builtin(instance_index)` (96 bytes tightly packed per draw,
     using `#[repr(C)] #[derive(bytemuck::Pod, bytemuck::Zeroable)]` structs
     into a reusable `Vec<PerDraw>` scratch buffer — zero per-draw heap
     allocation). Note: verify `PerDraw` WGSL storage alignment (96 B = 6×16 B
     is 16-byte aligned).
   - Key `SceneRenderer::meshes` by `mesh.id()` (O(1) lookup, zero SipHash)
     with simple frame-age eviction (e.g. drop meshes unused for > N frames) so
     temporary procedural meshes cannot leak GPU memory.
   - Cache line vertex buffers cleanly (e.g. ring/reusable dynamic vertex buffer
     uploaded via `queue.write_buffer` instead of `create_buffer_init` per draw).
   - In `SceneRenderer::render`: batch consecutive `Draw::Mesh` entries sharing
     the same `(mesh_id, shading)` into a single instanced draw call
     `draw_indexed(0..count, 0, first_instance..last_instance)` (preserving
     exact submission order and equal-depth tie semantics for both color pass
     and reverse-order ID pass!). Track `last_pipeline` and `last_mesh_id` to
     skip redundant `set_pipeline` / `set_vertex_buffer` / `set_index_buffer`
     calls.

**Acceptance & Tests:**
- `cargo test -p nsh-render-cpu --test golden` passes unchanged.
- `cargo test -p nsh-render-wgpu --test neutral_parity --test pick_parity` pass.
- New unit/integration test rendering 10,000 cubes through `SceneRenderer`
  (single-draw API and instanced API) asserting correct batching, ID picking
  at multiple instances, and fast CPU prepare/encode time.
- `scripts/verify.sh` passes completely.

---

### WP2 — Driven Pacing, Non-Blocking macOS Presenter & Pause-When-Clean Clocking (Roadmap Items 15 part 2, 2, 4)

**Problem:**
- Driven mode on macOS shows `~4.85 ms` `submit→present` and `~3.74 ms` host
  CPU/frame due to: (a) `COMPLETION_POLL = 4 ms` waking loop (completion
  callback sends to `generation.completed` without waking `self.rx`),
  (b) 3× `RenderEvent::Stats` JSON serializations per frame, and
  (c) `DispatchQueue::main().exec_sync` blocking the worker on the main thread.
- Visible but idle viewports keep `CADisplayLink` firing at 60/120 Hz.

**Scope & Files:**
- `crates/nsh-render-core/src/{presenter.rs,source.rs}`
- `crates/nsh-render-runtime/src/{runtime.rs,source.rs}`
- `crates/nsh-render-wgpu/src/{lib.rs,clock.rs,control.rs,present/mod.rs,worker/mod.rs,worker/render.rs}`
- `crates/nsh-render-macos/src/{host.rs,presenter.rs,clock.rs,view.rs,cpu.rs}`

**Design:**
1. **Faster completion wakeup & stats deduplication (`nsh-render-wgpu`, `nsh-render-macos`):**
   - Wake `self.rx` (e.g., via `try_send(WorkerMessage::Wake)` inside the
     `on_submitted_work_done` / readback completion callback, or `select!` on
     `self.rx` and `generation.completed`) AND tighten in-flight polling (e.g.,
     short adaptive poll when GPU work is in flight rather than fixed 4 ms sleep)
     so `submit→present` drops from ~4.85 ms to sub-millisecond/GPU-bound.
   - Eliminate redundant per-frame `RenderEvent::Stats` emission (keep
     authoritative stats emitted once per presented frame / diagnostic cadence
     without 3× redundant JSON serialization per frame, ensuring all existing
     tests and `frameStats` listeners still receive up-to-date `displayed`,
     `presentMode`, `readbackBytes`, and timing fields).
2. **Non-blocking coalescing macOS presenter (`nsh-render-macos`, `nsh-render-core`, `nsh-render-wgpu`):**
   - **CRITICAL safety fix #1 (IOSurface lifetime):** Ensure `SharedSurface`
     (or the macOS async mailbox wrapper) retains the `IOSurfaceRef`
     (`CFRetain` / `CFRelease` on drop) BEFORE returning from `frame_sink`, so
     a pool rebuild on resize or device loss can NEVER cause use-after-free
     while a delivery is queued on the main queue.
   - **CRITICAL safety fix #2 (slot overwrite race):** Track per-slot
     presenter hold (e.g., associate each `TargetSlot` with a weak/atomic hold
     or release flag tied to `FrameDelivery` drop, or keep `slot.presented_hold`
     until the delivery drops) so `TargetPool::free_slot` NEVER recycles slot A
     while `frame_A` is still popped/pending for `layer.setContents(surface_A)`
     on the main thread!
   - Replace `DispatchQueue::main().exec_sync` in `crates/nsh-render-macos/src/host.rs`
     with a coalescing mailbox (`Arc<CoalescingMailbox>` holding
     `Mutex<Option<FrameDelivery>>` + `AtomicBool` scheduled flag +
     `DispatchQueue::main().exec_async`): newer frames replace undelivered
     ones immediately (dropping the superseded `FrameDelivery` and returning
     its `FrameLease` credit immediately). On `MacHost::drop`, set `alive = false`
     and drain/drop any queued `FrameDelivery`.
3. **Pause-when-clean display link (`nsh-render-core`, `nsh-render-runtime`, `nsh-render-wgpu`, `nsh-render-macos`):**
   - Mirror the existing `max_frame_rate` / `add_frame_rate_listener` pattern
     with demand/wake hooks (with safe defaults on `Renderer` and `Runtime` so
     BYOR sources do not break): `needs_tick(&self) -> bool` (default `true` for
     unknown driven sources) + `add_wake_listener` / `remove_wake_listener`.
   - Fix `WgpuHandle::resize`, `set_scale_factor`, and `set_continuous(true)` to
     mark the view dirty and notify wake listeners.
   - Track per-view `needs_tick` (`dirty || continuous || busy_deferred || pending_readbacks`)
     in `ViewportControl`. In `DomainClock::tick`, skip sending `Tick` to
     subscribers whose `needs_tick` is false.
   - In `nsh-render-macos/src/clock.rs`, pause `CADisplayLink` (`setPaused(true)`)
     when `!source.needs_tick()` (and `force_hidden.is_none()`), and unpause via
     main-queue dispatch on any wake listener notification (with double-check
     after pause to prevent lost wakeups).

**Acceptance & Tests:**
- Existing clock, presenter, characterization, and credit tests pass.
- New tests:
  - Async coalescing mailbox test verifying superseded deliveries drop
    immediately and release `FrameLease` credits + drain on drop.
  - Per-slot hold test verifying a slot cannot be reused while its delivery
    is unpresented.
  - Pause-when-clean test with injected clock verifying clean viewports stop
    receiving ticks and wake immediately on prop update, resize, continuous
    toggle, readback completion, or device recovery.
- `scripts/verify.sh` passes completely.

---

### WP3 — Windows Composed Device-Loss Recovery & Web `register_scene` + `device.lost` Recovery (Roadmap Items 6, 3, 11)

**Scope & Files:**
- `crates/nsh-render-windows/src/{composed.rs,host.rs,presenter/mod.rs}`
- `crates/nsh-render-web/Cargo.toml`
- `crates/nsh-render-web/src/{lib.rs,components.rs,runtime.rs,options.rs}`
- `crates/nsh-render/src/lib.rs`
- `examples/dcc-demo/native/src/lib.rs` (optional clean simplification if unified)

**Design:**
1. **Windows `ComposedPresenter` device-loss recovery (`nsh-render-windows`):**
   - Classify device-loss HRESULTs (`DXGI_ERROR_DEVICE_REMOVED`,
     `DXGI_ERROR_DEVICE_RESET`, `D2DERR_RECREATE_TARGET`, plus
     `devices.host.device.GetDeviceRemovedReason()`) in a dedicated helper.
   - Add `ComposedPresenter::recover_device_loss(&mut self)`: reject
     `self.frame.shared` with `reject(true)` (signaling the wgpu worker to
     re-handshake its shared pool), detach `self.inner.SetContent(None)`, drop
     `target`, `latency`, `swap`, and `devices`, and call
     `self.frame.reset_for_target()`.
   - Trigger `recover_device_loss` on device-loss errors in `present_frame`
     (`EndDraw`, `Present`, `consume`/D3D11 wait/copy) and `resize`
     (`CreateSwapChainForComposition`, `ResizeBuffers`, `GetBuffer`,
     `CreateBitmapFromDxgiSurface`). On the next placement/frame,
     `PresenterDevices::make()` lazily recreates the D3D11/D2D1 device and
     swap chain, and `track_host` naturally detects the new `IUnknown` identity
     and re-opens the worker's shared pool.
   - Add bounded retry/backoff guard so a permanently removed device logs clearly
     and emits `RenderEvent::Error` instead of infinite tight-looping.
2. **Web `device.lost` recovery & lazy `register_scene` parity (`nsh-render-web`, `nsh-render`):**
   - Add `wasm-bindgen-futures` (wasm32 target dependency in `nsh-render-web`
     under `renderer` feature) to drive async device acquisition and recovery.
   - Refactor `WebDomain<S>` in `crates/nsh-render-web/src/runtime.rs` to hold
     `Mutex<WebDomainState>` (`Empty | Requesting | Ready { device, queue, adapter, generation } | Recovering { generation, attempts } | Failed(RenderError)`).
   - Provide a synchronous constructor `WebSceneRuntime::lazy(options)` that
     starts in `Empty` and kicks off `spawn_local` device acquisition on first
     attach/spawn, buffering updates/size/scale until `Ready`, then emitting
     `deviceReady` and marking views dirty.
   - Wire `device.set_device_lost_callback(...)` on every acquired WebGPU
     device: record loss, emit `RenderEvent::Error(ERR_NSH_RENDER_DEVICE_LOST)`,
     transition to `Recovering`, run bounded backoff retries (`RecoveryOptions`,
     using JS `setTimeout` promise), bump `generation` on re-acquisition,
     mark all live views dirty, and emit `deviceRecovered` (or
     `ERR_NSH_RENDER_RECOVERY_EXHAUSTED` on exhaustion).
   - In `WorkerState::tick`, detect `self.generation != domain_generation`:
     replace `device`/`queue`/`generation`, drop `renderer`/`target`/`slots`,
     bump `slots_generation`, update `outlet.set_generation(generation)`, and
     guard `complete_readback` against stale generations / unmap-after-destroy.
   - Enable `nsh_render::register_scene` on `wasm32` (under `feature = "wgpu"` /
     `renderer`) via a `PlainWebScene<S>` adapter wrapping any
     `nsh_render_scene::Scene + Send + 'static` (no-op `advance`), so apps can
     register neutral scenes in `components!` across macOS, Windows, and Web
     without `#[cfg(not(target_arch = "wasm32"))]`.

**Acceptance & Tests:**
- Windows cross-compilation (`--target x86_64-pc-windows-msvc` + `--tests`)
  passes, including unit tests for composed device-loss HRESULT classification
  and recovery state transitions.
- wasm32 cross-compilation (`--target wasm32-unknown-unknown`, both default and
  `--no-default-features` standalone presenter) passes; unit tests cover
  `WebDomainState` recovery state machine and `register_scene` wasm expansion.
- `scripts/verify.sh` passes completely.

---

### WP4 — Target Capabilities: MSAA, HDR, Alpha Composition & `renderScale` (Roadmap Items 8, 11)

**Scope & Files:**
- `crates/nsh-render-core/src/{presentation.rs,protocol.rs,stats.rs}`
- `crates/nsh-render-runtime/src/options.rs`
- `crates/nsh-render-component/src/{control.rs,pending.rs}`
- `crates/nsh-render-wgpu/src/{capabilities.rs,device/,present/,worker/,lib.rs,neutral.rs}`
- `crates/nsh-render-scene-wgpu/src/lib.rs`
- `crates/nsh-render-macos/src/{host.rs,presenter.rs,view.rs}`
- `crates/nsh-render-windows/src/{composed.rs,host.rs,presenter/}`
- `crates/nsh-render-web/src/{components.rs,presenter.rs,runtime.rs}`
- `ts/render-component.ts`

**Design:**
1. **Options & Capability Probing:**
   - Extend `ColorSpace` with `Hdr` (extended linear sRGB, wire `"hdr"`) and
     `FrameFormat` with `Rgba16Float` (wire `"rgba16f"`).
   - Extend `RenderOptions` with `color_space: ColorSpace` (default `Srgb`) and
     `alpha: AlphaMode` (default `Opaque`).
   - Support probing actual adapter/presenter capabilities when device is
     created (or granting guaranteed WebGPU 4× MSAA, premultiplied alpha, and
     HDR where platform presenter + adapter support `Rgba16Float`, while keeping
     transparent `targetChanged` downgrade reporting for unsupported combos
     like 8× MSAA on adapters that don't support it).
2. **MSAA (4× resolve path):**
   - Keep presentable surfaces (`IOSurface`, D3D12 `SharedTexture`, `Readback`)
     at `sample_count = 1`.
   - When granted `sample_count > 1`, allocate a matching multisampled color
     attachment texture/view in `TargetPool` (one per pool or per slot) and
     expose `resolve_target: Option<&wgpu::TextureView>` + `sample_count: u32`
     on `WgpuTarget` (with `view` being the MSAA color attachment and
     `resolve_target` being the presentable slot view).
   - Update `SceneRenderer::new(device, target_format, sample_count)` (with a
     compat helper or clean update across `nsh-render-wgpu` and `nsh-render-web`):
     set `MultisampleState { count: sample_count, .. }` on `flat`/`lambert`/`line`
     pipelines and color `depth` texture; pass `resolve_target` in color pass.
   - **MSAA + Picking:** When `sample_count > 1`, allocate a dedicated 1× depth
     buffer for the on-demand `R32Uint` ID pass (depth compare `Less`, depth
     write `true`, drawing in forward order) so MSAA color passes and 1× integer
     ID picking work cleanly together!
3. **Alpha composition:**
   - macOS: set `layer.setOpaque(alpha == AlphaMode::Opaque)` based on
     capabilities/options.
   - Windows: use `D2D1_ALPHA_MODE_PREMULTIPLIED` in `presenter/shared.rs` when
     premultiplied alpha is requested (instead of hardcoded `D2D1_ALPHA_MODE_IGNORE`),
     and `Clear` to transparent before `DrawBitmap` in `composed.rs`.
   - Web: un-premultiply RGB before PNG encode when alpha is premultiplied so
     transparent web viewports composite properly over HTML backgrounds.
4. **HDR (`Rgba16Float`):**
   - Support 8 bpp (`Rgba16Float`) in IOSurface (`kCVPixelFormatType_64RGBAHalf`,
     `kCGColorSpaceExtendedLinearSRGB`, `layer.setWantsExtendedDynamicRangeContent(true)`),
     Windows D3D12 shared texture (`DXGI_FORMAT_R16G16B16A16_FLOAT` +
     `IDXGISwapChain3::SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)`),
     and readback row stride (`bytes_per_texel`). Replace hardcoded `* 4`
     `target_bytes` calculations with format-derived bytes-per-texel.
5. **`renderScale` prop:**
   - Add `props::RENDER_SCALE = "renderScale"`, `HostProp::RenderScale(Option<f32>)`
     (validated finite, clamped to `0.25..=2.0`, default `1.0`),
     `PreSpawnMessage::RenderScale(Option<f32>)`, `RenderStats::render_scale`,
     and `renderScale?: number` in `ts/render-component.ts`.
   - In macOS, Windows, and Web hosts, compute physical target size as
     `round(logical * display_scale * render_scale)` and pass
     `effective_scale = display_scale * render_scale` to `set_scale_factor`
     so `NeutralScene::pick_origin` (texels per logical point) stays exact.

**Acceptance & Tests:**
- Unit tests in `nsh-render-wgpu` for MSAA 4× grant + render + picking parity
  (with 1× CPU reference or non-empty antialiased coverage + exact pick ID),
  alpha mode grant, HDR format capability resolution, and `renderScale` clamping
  + physical size calculation.
- `scripts/verify.sh` passes completely.

---

### WP5 — Advanced Picking, Auxiliary Queries & Web Picking (Roadmap Item 9)

**Scope & Files:**
- `crates/nsh-render-scene/src/lib.rs`
- `crates/nsh-render-scene-wgpu/src/{lib.rs,neutral.wgsl}`
- `crates/nsh-render-cpu/src/{raster.rs,runtime.rs}`
- `crates/nsh-render-wgpu/src/{neutral.rs,texel_readback.rs}`
- `crates/nsh-render-web/src/runtime.rs`

**Design:**
1. **Extended Pick Vocabulary (`nsh-render-scene`):**
   - Add `PickKind` (`Point`, `Hover`, `Box { min: [f32; 2], max: [f32; 2] }`)
     and optional `PickChannels` bitflags/struct (`id`, `depth`, `normal`, `uv`),
     plus `camera_generation: Option<u64>` tag on pick requests and results.
   - Add additive `Frame` methods keeping `Frame::pick(pos)` unchanged:
     - `Frame::pick_hover(&mut self, position: [f32; 2]) -> PickId` (coalesces
       so at most one hover pick per frame)
     - `Frame::pick_box(&mut self, min: [f32; 2], max: [f32; 2]) -> PickId`
     - `Frame::pick_query(&mut self, query: PickQuery) -> PickId` (requests
       auxiliary depth/normal/UV + optional `camera_generation`)
   - Extend `PickResult` (or add defaulted `Scene::picked_box` / fields on
     `PickResult` with backward-compatible defaults: `draws: Vec<DrawId>` for
     box select, `depth: Option<f32>`, `normal: Option<[f32; 3]>`,
     `uv: Option<[f32; 2]>`, `camera_generation: Option<u64>`, `kind: PickKind`).
   - Add an optional `uvs: Vec<[f32; 2]>` on `Mesh` (default empty / `[0.0, 0.0]`
     when not provided) so UV queries return exact interpolated UVs without
     breaking existing `Mesh::new`.
   - Add a lightweight multi-viewport selection arbitration helper
     (`SelectionCoordinator` / monotonic generation arbitration) in
     `nsh-render-scene` so multi-viewport apps resolve competing picks cleanly.
2. **wgpu & CPU Backends (`nsh-render-scene-wgpu`, `nsh-render-wgpu`, `nsh-render-cpu`):**
   - `nsh-render-scene-wgpu`: allocate auxiliary `normal_target` (`Rgba16Float`
     or `Rgba8Snorm`), `uv_target` (`Rg32Float` / `Rgba16Float`), and readable
     depth (`R32Float` auxiliary pass or `COPY_SRC` depth) **strictly on demand**
     only when a frame requests those channels!
   - Support rectangular `ReadbackRequest` (clamped to viewport &
     `MAX_READBACK_BYTES`) in `NeutralScene` for `pick_box`, deduplicating
     non-zero `DrawId`s in sorted order.
   - Implement matching box select, hover, depth, normal, and UV queries in
     `nsh-render-cpu` so `pick_parity` tests verify both backends agree.
3. **Real Web GPU Picking (`nsh-render-web/src/runtime.rs`):**
   - Stop stubbing picks to `None`. When `!frame.picks().is_empty()` and
     `renderer.id_target()` is present, copy the requested 1×1 / rect region
     into a pooled staging buffer (256-byte aligned row stride) in the same
     `CommandEncoder` before `queue.submit`, `map_async(Read)` in parallel with
     the frame readback, guard with `self.generation`, decode `DrawId`(s), call
     `self.scene.picked(result)`, drain events, and mark dirty.

**Acceptance & Tests:**
- `pick_parity` expanded to verify point pick, hover pick, box select, depth,
  normal, UV, and `camera_generation` pass-through across `nsh-render-wgpu` and
  `nsh-render-cpu`.
- Unit tests for `SelectionCoordinator` multi-viewport arbitration and web
  picking decode/generation gating.
- `scripts/verify.sh` passes completely.

---

### WP6 — Complete Input Model (Roadmap Item 10)

**Scope & Files:**
- `crates/nsh-render-core/src/{input.rs,update.rs,protocol.rs}`
- `crates/nsh-render-component/src/{pointer.rs,keymap.rs (new),lib.rs}`
- `crates/nsh-render-macos/src/{input.rs,view.rs}`
- `crates/nsh-render-windows/src/host.rs`
- `crates/nsh-render-web/src/components.rs`
- `ts/render-component.ts`

**Design:**
1. **Core Input Extensions (`nsh-render-core`):**
   - Add `RenderInput::Text { text: String, composition: TextPhase }` (covering
     `Commit`, `Preedit { cursor }`, `Cancel`) for text & IME input.
   - Add `camera_generation: Option<u64>` (via a helper/optional field or
     `RenderUpdate::CameraGeneration(u64)` / `RenderInput` tag — keeping
     `RenderUpdate` & `RenderInput` clean and scene-vocabulary-free for I6!).
   - Extend `UpdateQueue` coalescing tests for hover moves (`buttons == NONE`),
     multi-pointer moves (distinct `PointerId`s do NOT coalesce), and IME/text
     barriers.
2. **macOS Native Input (`nsh-render-macos`):**
   - Wire `rotateWithEvent:` into `RenderInput::Pinch { phase, position, magnification: 0.0, rotation }`.
   - Add text & IME handling (`insertText` / `setMarkedText` / `unmarkText` or
     `interpretKeyEvents:` opt-in for text characters) emitting
     `RenderInput::Text`.
   - Wire AppKit trackpad/indirect touch events (`touchesBeganWithEvent:`,
     `touchesMovedWithEvent:`, `touchesEndedWithEvent:`,
     `touchesCancelledWithEvent:`) as `PointerDevice::Touch` with distinct
     `PointerId`s.
3. **Cross-Platform Pointer, Keyboard, Focus & Pinch (`nsh-render-component`, Windows, Web, `ts/render-component.ts`):**
   - Upgrade `PointerAdapter` in `nsh-render-component/src/pointer.rs`:
     - Support hover `Move` (no button pressed), `Enter`, and `Leave`.
     - Track multi-button `ButtonMask` chords properly.
     - Emit `Capture { captured: true/false }` on button press/release/cancel.
     - Fix mouse `pressure` from hardcoded `0.5` to `0.0` (matching
       `input.rs` contract) and pass through real `pressure`/`tilt`/`device`/`pointerId`
       for pen & touch payloads.
   - Add portable `keymap.rs` in `nsh-render-component` mapping DOM
     `KeyboardEvent.code` / portable key names → `nsh_render_core::Key` +
     modifiers, shared by Windows and Web host commands (`"key"`, `"text"`,
     `"focus"`, `"pinch"`).
   - Update `RenderHost::scroll` on Web to accept and forward `precise` and
     `modifiers` instead of hardcoding them.
   - Update `ts/render-component.ts` to forward hover, enter/leave,
     Ctrl+wheel/gesture pinch, and keyboard/focus commands cleanly.

**Acceptance & Tests:**
- Portable unit tests in `nsh-render-core` and `nsh-render-component` covering
  hover/enter/leave, multi-button chords, capture transitions, pen pressure/tilt,
  multi-touch coalescing, IME/text barriers, and DOM/portable keymap coverage.
- `scripts/verify.sh` passes completely (including macOS, Windows, and wasm32
  checks).

---

### WP7 — Public Capture & Reset/Recovery APIs + Protocol/TS Declaration Sync (Roadmap Item 11)

**Scope & Files:**
- `crates/nsh-render-core/src/{protocol.rs,source.rs}`
- `crates/nsh-render-runtime/src/{runtime.rs,source.rs}`
- `crates/nsh-render-component/src/{control.rs,pending.rs,capture.rs}`
- `crates/nsh-render-wgpu/src/{lib.rs,runtime.rs,worker/mod.rs}`
- `crates/nsh-render-macos/src/{host.rs,presenter.rs,capture.rs}`
- `crates/nsh-render-windows/src/{host.rs,composed.rs,presenter/shared.rs,capture.rs}`
- `crates/nsh-render-web/src/{components.rs,presenter.rs,runtime.rs}`
- `ts/render-component.ts`

**Design:**
1. **Public Reset & Recovery API:**
   - Add defaulted `SourceView::reset(&self)` and `SourceView::recover(&self)`
     in `nsh-render-core/src/source.rs` (zero scene vocabulary; satisfies I3/I6/I7).
   - Wire `ViewHandle::reset(&self)` (`nsh-render-runtime`) → `RuntimeView` →
     `WgpuHandle::reset(&self)` (make non-blocking/bounded on the worker
     control plane so calling reset from the UI thread can NEVER deadlock if
     the channel is full!).
   - Define `protocol::commands::{RESET, RECOVER, CAPTURE}` and
     `protocol::events::CAPTURE_READY` in `nsh-render-core/src/protocol.rs`.
   - Handle `RESET` / `RECOVER` in `nsh-render-component` (`PreSpawnMessage`)
     and across macOS, Windows, and Web hosts.
2. **Public Capture API (without `readback-frames`):**
   - Accept `commands::CAPTURE` with `{ requestId, path? }` across all three
     hosts and emit `events::CAPTURE_READY` (`{ requestId, width, height, path?, pngBase64? }`)
     or `events::ERROR` on failure:
     - **macOS:** reuse AppKit `bitmapImageRepForCachingDisplayInRect` /
       IOSurface PNG encode (writes to `path` if provided, or returns PNG bytes).
     - **Windows:** add a one-shot D3D11 staging-texture copy from the
       presenter's snapshot texture (works directly on zero-copy `Frame::Shared`
       without needing `readback-frames`!).
     - **Web:** return the latest presented PNG bytes directly.
3. **Protocol Schema & TypeScript Declaration Generator + Drift Test:**
   - Add a pure-data `protocol::typescript_declarations() -> String` (or
     structured schema metadata) in `nsh-render-core/src/protocol.rs` covering
     `HOST_PROPS`, `HOST_EVENTS`, `HOST_COMMANDS`, `RenderHostProps`,
     `FrameStats`, and `RenderHostEvents`.
   - Sync `ts/render-component.ts` (including fixing the existing drift on
     `presentSkipped`, `presentSkippedNotReady`, `presentSkippedCompositor` and
     adding `renderScale`, `captureReady`, and typed `reset()` / `recover()` /
     `capture()` ref helpers).
   - Add a workspace test asserting `ts/render-component.ts` stays in sync with
     `nsh-render-core::protocol` so future Rust↔TS protocol drift fails CI
     immediately.

**Acceptance & Tests:**
- Unit tests for non-blocking `reset` under a full update channel, `capture`
  command routing, and Rust↔TS protocol parity test in `nsh-render-core`.
- `check_no_readback_frames` in `scripts/verify.sh` remains green.
- `scripts/verify.sh` passes completely.

---

### WP8 — Revisioned Resource Cache, Memory Budget, Async Upload, Hot Reload & GPU Profiling (Roadmap Items 12, 13)

**Scope & Files:**
- `crates/nsh-render-core/src/{stats.rs,protocol.rs}`
- `crates/nsh-render-wgpu/src/device/{cache.rs,domain.rs,context.rs,options.rs,adapter.rs,tests.rs}`
- `crates/nsh-render-wgpu/src/{lib.rs,texel_readback.rs,worker/pacing.rs,worker/generation.rs,worker/render.rs,worker/mod.rs}`
- `crates/nsh-render-windows/src/presenter/stages.rs`
- `ts/render-component.ts`

**Design:**
1. **Revisioned Resource Cache, Eviction & Memory Budget (`nsh-render-wgpu/src/device/cache.rs`):**
   - Introduce `ResourceId(Arc<str>)` and `ResourceKey { id: ResourceId, revision: u64 }`
     scoped by `device_generation: u64`. Keep `WgpuContext::shared_resource(&self, key: &'static str, ...)`
     working as a convenience wrapper (`revision = 0`, `bytes = 0`).
   - Add `WgpuOptions::memory_budget: Option<u64>` (default `None`) plus
     `CacheStats { entries, bytes, pool_bytes, budget_bytes, hits, misses, evictions }`.
   - Track per-entry `bytes: u64` and `last_used_seq: u64`; implement LRU
     eviction (`evict`, `trim_to_budget`, `clear_unused`) respecting active
     references (`Arc::strong_count == 1` preferred, or forced eviction on
     explicit `evict`).
   - Release the cache mutex during resource creation via per-key in-flight
     state (`Loading(Arc<(Mutex<bool>, Condvar)>)`) so parallel viewports never
     block each other on shader compilation or texture upload.
2. **Async Upload / Pipeline Compilation & Shader Hot Reload:**
   - Add `WgpuContext::shared_resource_async(...) -> AsyncResource<T>`
     (`Pending | Ready(Arc<T>) | Failed(RenderError)`) running creation on a
     bounded background thread using cloned `Arc<wgpu::Device>`/`Arc<wgpu::Queue>`,
     stamped with `device_generation` (discarded if generation changed or
     cancelled on scene teardown) and waking domain workers on completion.
   - Add `WgpuContext::create_shader_checked` / `reload_resource(id, revision, bytes, create)`
     wrapping wgpu validation in `device.push_error_scope(wgpu::ErrorFilter::Validation)`
     / `pop_error_scope()`: invalid WGSL returns `RenderError` (emitted as
     `RenderEvent::Error`) while keeping the previous valid revision alive and
     never triggering device-loss recovery; valid reloads bump revision and wake
     all viewports in the domain.
3. **GPU Timestamp Queries, Percentiles & Scene Readback Bytes (`nsh-render-wgpu`, `nsh-render-core`):**
   - In `device/adapter.rs`, opportunistically request `wgpu::Features::TIMESTAMP_QUERY`
     when `adapter.features()` supports it (never failing device creation when
     absent).
   - Add `GpuProfiler` owned inside `DeviceGeneration` (declared **before** `cx`
     to preserve drop order!): ring of `QuerySet` + resolve/staging buffers
     matching `pool_slots`, recording frame start/end and optional named pass
     ranges exposed via `WgpuTarget::timestamp_writes(...)`, polling mapped
     results alongside `TexelReadbackService::poll` and converting ticks via
     `queue.get_timestamp_period()`.
   - Upgrade `Phase` in `worker/pacing.rs` and `windows/presenter/stages.rs`
     with a bounded fixed-capacity sample ring (zero hot-path allocation) to
     report `p50`/`p95`/`p99` at each 1-second window roll.
   - Track `scene_readback_bytes` in `TexelReadbackService` and surface
     `gpu_ms`, `gpu_ms_max`, `gpu_ms_p95`, `encode_ms_p95`, `present_ms_p95`,
     `scene_readback_bytes`, and `cache_bytes` in `RenderStats` / `protocol.rs`
     / `ts/render-component.ts` (keeping `RenderStats: Copy` and keeping
     presentation `readback_bytes == 0` on zero-copy paths!).

**Acceptance & Tests:**
- Unit tests for revisioned cache keys, concurrent non-blocking creation, LRU
  eviction under `memory_budget`, async resource cancellation across generation
  bump, invalid WGSL error-scope survival on hot reload, percentile math, GPU
  timestamp query collection (gracefully skipping when adapter lacks feature),
  and separate `scene_readback_bytes` accounting.
- Rust↔TS protocol parity test updated and green.
- `scripts/verify.sh` passes completely.

---

### WP9 — Automated Verification: Multi-Viewport, Storms, Soak & Perf Regression + Docs Sync (Roadmap Item 14)

**Scope & Files:**
- `crates/nsh-render-wgpu/src/worker/tests/{multi_viewport.rs,resize_storm.rs,loss_storm.rs}`
  (registered in `worker/tests.rs`)
- `crates/nsh-render-wgpu/tests/{soak.rs,bench_regression.rs}`
- `.github/workflows/` (if workflow exists; inspect before touching)
- `docs/roadmap.md`, `docs/architecture.md`

**Design:**
1. **Deterministic stress & multi-viewport suites (run in default `cargo test --workspace`):**
   - `multi_viewport.rs`: 4 viewports on one `WgpuDeviceDomain`, shared
     revisioned cache, independent `frameRate`/`renderScale`/visibility/reset,
     destroying 1 viewport while 3 continue, domain-wide device loss recovering
     all surviving viewports.
   - `resize_storm.rs`: rapid sequence of `resize()` + `set_scale_factor()` +
     `renderScale` changes interleaved with ticks and pick readbacks, verifying
     zero panics, clean pool drain, and final settled extent.
   - `loss_storm.rs`: rapid repeated device losses across multiple viewports
     under short test backoffs (1–5 ms), verifying cache invalidation,
     `RECOVERY_EXHAUSTED` exhaustion, and recovery budget reset after `stable_for`.
2. **Soak & performance regression suites:**
   - `tests/soak.rs` (`#[ignore = "soak test; run with --ignored"]`): sustained
     multi-viewport render + resize + pick + cache eviction + periodic device
     loss verifying stable slot counts, zero leaked in-flight buffers, and
     bounded cache memory.
   - `tests/bench_regression.rs`: deterministic throughput verification of
     built-in `Scene` (1,000+ and 10,000+ draws) confirming WP1/WP2
     improvements hold without regressing back into microsecond-per-draw
     behavior.
3. **Documentation sync:**
   - Update `docs/roadmap.md` and `docs/architecture.md` statuses and technical
     notes to accurately match every landed Phase 1 capability.

**Acceptance & Tests:**
- Full `scripts/verify.sh` (all 21+ steps) passes.
- `cargo test -p nsh-render-wgpu --test soak -- --ignored` passes cleanly in a
  short bounded run.
- `git diff` reviewed cleanly against every invariant in `docs/architecture.md`.
