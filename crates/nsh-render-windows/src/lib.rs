//! Win32/Direct2D native-component registration and the Windows presenter
//! for nsh-render.
//!
//! Frames take one of two paths. When the worker's D3D12 device sits on the
//! window's adapter it renders into shared textures
//! (`PresentMode::SharedTexture`), and the host's D3D11/Direct2D device draws
//! them straight from their NT handles — no CPU copy at all. Otherwise every
//! frame arrives as an asynchronous CPU readback (`PresentMode::Readback`):
//! one full-frame pixel copy per frame, whose RGBA8 pixels become a cached
//! `ID2D1Bitmap1` that `NativeComponent::draw` draws into the view's bounds.
//! The presenter opens the shared pool on the first shared frame and reports
//! back through the pool's handshake; a pool it cannot open (another adapter,
//! a device replaced mid-flight) falls back to readback instead of leaving the
//! viewport blank, and a capture run asks for readback because a shared frame
//! has no pixels to dump. Each shared frame is copied into a window-owned
//! texture in the paint that receives it, and the worker's slot is released in
//! that same submission, so the copy — not the shared texture — is what a later
//! paint redraws. Off Windows this crate is empty.
//!
//! Registration is lazy: the worker — and with it the domain's device — is
//! spawned by the first `draw`, which is the first moment the host
//! adapter's LUID can be read from the window's device context. The domain
//! is pinned to that adapter before any device exists, so the shared
//! texture a later presenter revision introduces can cross from wgpu's
//! D3D12 device to the host's D3D11 one.
//!
//! The component brings its own frame clock: NSH's Windows host has no
//! display link a component could arm, so a thread of its own paces on the
//! compositor (`DwmFlush`, or a frame at 60 Hz without one) and calls
//! `WgpuDeviceDomain::tick` while the window paints.

#![cfg(target_os = "windows")]

use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub use nsh_platform_windows::Components;
use nsh_platform_windows::windows::Win32::Graphics::Dwm::DwmFlush;
use nsh_platform_windows::{
    ComponentContext, NativeComponent, Wheel,
    windows::Win32::Foundation::{CloseHandle, HANDLE},
    windows::Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR,
            ID2D1Bitmap1, ID2D1Device2, ID2D1DeviceContext,
        },
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
            ID3D11Device1, ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence,
            ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC},
        Dxgi::IDXGISurface,
    },
    windows::core::{IUnknown, Interface},
};
use nsh_render::{
    ButtonMask, FrameGate, Modifiers, PhysicalSize, PointerButton, PointerDevice, PointerId,
    PointerInput, PointerPhase, RenderFrame, RenderInput, SceneUpdate,
};
use nsh_render_wgpu::{
    AdapterLuid, RenderEvent, SharedTexturePool, WgpuDeviceDomain, WgpuFrame, WgpuHandle, WgpuScene,
};
use serde_json::{Value as JsonValue, json};

/// How long after the last `draw` the clock keeps ticking. A window that
/// stops painting — minimized, covered by another window, or on a locked
/// session — stops driving its worker; the first paint after that starts it
/// again. NSH's Windows host gives a component no visibility callback, so
/// `draw` (which the window calls per painted frame) is the only signal.
const IDLE: Duration = Duration::from_millis(500);

/// Registers a wgpu scene as an NSH native component.
pub fn register_wgpu<S, F>(
    components: &Components,
    name: &'static str,
    domain: WgpuDeviceDomain,
    make_scene: F,
) where
    S: WgpuScene,
    F: Fn() -> S + 'static,
{
    components.register(
        name,
        Rc::new(move |context| {
            Box::new(NativeRenderComponent::new(
                context,
                domain.clone(),
                &make_scene,
            ))
        }),
    );
}

struct NativeRenderComponent {
    /// Set false before the worker shuts down: no frame callback may
    /// invalidate the window after that.
    alive: Arc<AtomicBool>,
    /// The newest frame the worker's callback accepted, taken by the next
    /// `draw`.
    latest: Arc<Mutex<Option<WgpuFrame>>>,
    /// `draw`'s side: the trait hands out `&self` there, so the cached
    /// bitmap, the resize bookkeeping and the capture request live in a
    /// cell, touched from the window's thread only.
    state: RefCell<DrawState>,
    /// The domain's clock (one thread per domain, shared by its viewports)
    /// and the id `Drop` releases it by.
    clock: Arc<ClockShared>,
    domain_id: u64,
    /// The mouse the window's views forwarded, as the scene hears it.
    pointer: RefCell<PointerTrack>,
    /// The domain this viewport's worker belongs to, kept so the first
    /// `draw` can pin it to the host's adapter before any device exists.
    domain: WgpuDeviceDomain,
    /// Everything needed to spawn the worker, taken by the first `draw`:
    /// the host adapter's LUID is only knowable from a live device context,
    /// so the worker — and with it the domain's device — starts on the
    /// first paint, not at registration.
    spawn: RefCell<Option<Box<dyn FnOnce() -> WgpuHandle>>>,
    /// The worker, once the first `draw` spawned it.
    handle: RefCell<Option<WgpuHandle>>,
    /// Worker-bound messages received before the worker existed, replayed
    /// in order right after the spawn.
    pending: RefCell<Vec<Pending>>,
    /// Set once the pending queue overflowed (the drop is logged once).
    pending_overflowed: bool,
}

/// A worker-bound message received before the first `draw` spawned the
/// worker, replayed in order right after the spawn.
enum Pending {
    Update(SceneUpdate),
    Continuous(bool),
    FrameRate(Option<u32>),
}

impl Pending {
    fn send(self, handle: &WgpuHandle) {
        match self {
            Self::Update(update) => handle.update(update),
            Self::Continuous(continuous) => handle.set_continuous(continuous),
            Self::FrameRate(rate) => handle.set_frame_rate(rate),
        }
    }
}

/// The pending queue's bound, matching the worker channel's default
/// (`WgpuOptions::update_capacity`): a window that never paints cannot
/// apply its updates anyway, so an unbounded queue would only grow until
/// it did.
const PENDING_LIMIT: usize = 4096;

impl NativeRenderComponent {
    fn new<S: WgpuScene>(
        context: ComponentContext,
        domain: WgpuDeviceDomain,
        make_scene: &dyn Fn() -> S,
    ) -> Self {
        let alive = Arc::new(AtomicBool::new(true));
        let latest: Arc<Mutex<Option<WgpuFrame>>> = Arc::new(Mutex::new(None));
        let frame_sink = Arc::new({
            let context = context.clone();
            let alive = alive.clone();
            let latest = latest.clone();
            let gate = Mutex::new(FrameGate::default());
            move |frame: WgpuFrame| {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                // A frame from a superseded device generation must never
                // reach the window: drop it at the sink.
                let current = gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .accept(frame.serial(), frame.generation());
                if !current {
                    return;
                }
                *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
                context.redraw();
            }
        });
        let business_context = context.clone();
        let error_context = context.clone();
        let stats_context = context.clone();
        let event_sink = Arc::new(move |event: RenderEvent| match event {
            RenderEvent::Business { name, data } => business_context.emit(&name, data),
            RenderEvent::Error(error) => error_context.emit(
                "error",
                json!({ "code": error.code, "message": error.message }),
            ),
            RenderEvent::Stats(stats) => {
                stats_context.emit("frameStats", nsh_render::stats_json(stats));
            }
            _ => {}
        });
        let spawn = {
            let domain = domain.clone();
            let scene = make_scene();
            move || domain.spawn(scene, frame_sink, event_sink)
        };
        // One clock per device domain: every viewport of a domain must feed
        // the workers the same time base, or the rate window and the tick
        // interval of one viewport would see another's epochs. The thread
        // stops with the last viewport of the domain and is never joined,
        // so dropping a viewport never blocks the window.
        let domain_id = domain.id();
        let clock = clock_for(&domain);
        // `NSH_RENDER_CAPTURE` writes one presented frame as a PNG: with no
        // desktop session it is the only way to verify a real run.
        // `NSH_RENDER_CAPTURE_AFTER=<serial>` delays the capture past the
        // first frames (default 8), so a run can capture a settled or a
        // recovered viewport instead of the startup one.
        let capture = std::env::var_os("NSH_RENDER_CAPTURE").map(|path| {
            let after = std::env::var_os("NSH_RENDER_CAPTURE_AFTER")
                .and_then(|after| after.to_str().map(str::to_owned))
                .and_then(|after| after.parse::<u64>().ok())
                .filter(|after| *after >= 1)
                .unwrap_or(8);
            (PathBuf::from(path), after)
        });
        Self {
            alive,
            latest,
            clock,
            domain_id,
            pointer: RefCell::new(PointerTrack::default()),
            state: RefCell::new(DrawState {
                capture,
                ..DrawState::default()
            }),
            domain,
            spawn: RefCell::new(Some(Box::new(spawn))),
            handle: RefCell::new(None),
            pending: RefCell::new(Vec::new()),
            pending_overflowed: false,
        }
    }

    /// Spawns the worker on the first `draw`: the host adapter's LUID is
    /// only knowable from the live device context, and the domain must be
    /// pinned to it before the worker creates the device. A pin that
    /// disagrees with an earlier viewport's keeps the device where it is;
    /// this viewport's frames then take the readback path (a shared texture
    /// cannot cross adapters).
    fn ensure_worker(&self, dc: &ID2D1DeviceContext) {
        if self.handle.borrow().is_some() {
            return;
        }
        let Some(spawn) = self.spawn.borrow_mut().take() else {
            return;
        };
        match host_adapter_luid(dc) {
            Some(luid) => {
                let pinned = self.domain.pin_adapter(luid);
                if pinned != luid {
                    log::warn!(
                        "nsh-render-windows: the host adapter {luid:?} differs from the domain's \
                         pinned adapter {pinned:?}; this viewport presents through CPU readback"
                    );
                }
            }
            None => log::warn!(
                "nsh-render-windows: cannot read the host adapter's LUID; shared-texture \
                 presentation stays disabled for this viewport"
            ),
        }
        let handle = spawn();
        let pending = std::mem::take(&mut *self.pending.borrow_mut());
        for message in pending {
            message.send(&handle);
        }
        *self.handle.borrow_mut() = Some(handle);
    }

    /// Delivers a worker-bound message, or queues it for the spawn replay
    /// when the first `draw` has not spawned the worker yet.
    fn deliver(&mut self, message: Pending) {
        match self.handle.get_mut() {
            Some(handle) => message.send(handle),
            None => {
                let pending = self.pending.get_mut();
                if pending.len() >= PENDING_LIMIT {
                    if !self.pending_overflowed {
                        self.pending_overflowed = true;
                        log::warn!(
                            "nsh-render-windows: the window never painted and {PENDING_LIMIT} \
                             updates are queued; dropping further ones until the first draw"
                        );
                    }
                } else {
                    pending.push(message);
                }
            }
        }
    }

    /// Keeps `state.host` on the window's current D3D11 device set. NSH
    /// recreates its devices after a device loss, and a pool opened on the old
    /// one cannot be drawn through the new one: a replacement asks the worker
    /// for a fresh pool and drops the readback bitmap that device made.
    fn track_host(&self, dc: &ID2D1DeviceContext, state: &mut DrawState) {
        let Some(fresh) = host_devices(dc) else {
            if !state.host_warned {
                state.host_warned = true;
                log::warn!(
                    "nsh-render-windows: cannot reach the window's D3D11 device; a shared \
                     texture cannot be presented here"
                );
            }
            if let Some(open) = state.shared.take() {
                open.pool.reject(true);
            }
            state.host = None;
            return;
        };
        let replaced = state
            .host
            .as_ref()
            .is_some_and(|old| old.identity != fresh.identity);
        if replaced {
            if let Some(open) = state.shared.take() {
                open.pool.reject(true);
            }
            state.bitmap = None;
            log::warn!(
                "nsh-render-windows: the window's D3D11 device was replaced; re-handshaking the \
                 shared texture pool"
            );
        }
        state.host = Some(fresh);
    }

    /// Adopts one arriving shared frame: opens its pool when new, copies the
    /// frame into the window's own snapshot and releases the worker's slot in
    /// the same submission.
    ///
    /// The copy is what makes the release early. The shared texture is read by
    /// that copy alone, so the worker may render into it again from its next
    /// tick; holding the slot until a newer frame replaced it cost about three
    /// vsyncs of turnaround, which three slots could not cover — the viewport
    /// rendered 53 frames a second instead of 60.
    fn prepare_shared(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut DrawState,
        pool: &Arc<SharedTexturePool>,
        slot: usize,
        value: u64,
        size: PhysicalSize,
        scale: f32,
    ) {
        let Some(host) = state.host.as_ref() else {
            // No device to open, copy or draw on: the pool cannot be consumed
            // here, so the worker should rebuild one once the device is back.
            pool.reject(true);
            return;
        };
        if state
            .shared
            .as_ref()
            .is_none_or(|open| !Arc::ptr_eq(&open.pool, pool))
        {
            state.shared = open_shared_pool(host, pool);
        }
        let Some(open) = state.shared.as_mut() else {
            return;
        };
        if !Arc::ptr_eq(&open.pool, pool) {
            // A pool the window already refused: its late frames are dropped.
            return;
        }
        let current = open
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.size == size && snapshot.scale == scale);
        if !current {
            open.snapshot = make_snapshot(host, dc, size, scale);
            if open.snapshot.is_none() {
                // Without a snapshot the frame cannot be shown at all: a fresh
                // pool ends in CPU readback if the window still cannot make
                // one.
                pool.reject(true);
                return;
            }
        }
        let Some(snapshot) = &open.snapshot else {
            return;
        };
        let Some(source) = open.textures.get(slot) else {
            return;
        };
        // The copy must see the worker's writes: a GPU-side wait on the
        // frame's fence, already signalled by the time the frame is delivered.
        if let Err(error) = unsafe { host.ctx4.Wait(&open.produced, value) } {
            log::warn!("nsh-render-windows: cannot wait for a shared frame: {error}");
            pool.reject(true);
            return;
        }
        // SAFETY: two live RGBA8 textures of the frame's size on the window's
        // device; the shared one is only read here. The copy reports failures
        // on the device's remove reason, which the identity check picks up.
        unsafe { host.imm.CopyResource(&snapshot.texture, source) };
        // The signal follows the copy in the same submission, so the worker
        // cannot render into the slot before this window stopped reading it.
        if let Err(error) = unsafe { host.ctx4.Signal(&open.consumed, value) } {
            log::warn!("nsh-render-windows: cannot release a shared frame: {error}");
        }
    }
}

/// The LUID of the adapter the window's Direct2D context renders on: `dc`
/// → its `ID2D1Device` → the DXGI device → the adapter's descriptor.
/// `None` means the host's device is not discoverable as DXGI; the caller
/// then never pins and the shared-texture path stays off.
fn host_adapter_luid(dc: &ID2D1DeviceContext) -> Option<AdapterLuid> {
    host_devices(dc).map(|host| host.luid)
}

impl Drop for NativeRenderComponent {
    fn drop(&mut self) {
        // No frame callback may invalidate the window after this.
        self.alive.store(false, Ordering::Release);
        release_clock(self.domain_id, &self.clock);
        // A worker that was never spawned (the window never painted) has
        // nothing to shut down.
        if let Some(handle) = self.handle.get_mut().take() {
            handle.shutdown();
        }
    }
}

impl NativeComponent for NativeRenderComponent {
    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        // The window is painting: the domain's clock keeps ticking for
        // [`IDLE`].
        *self
            .clock
            .last_draw
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        self.ensure_worker(dc);
        let mut state = self.state.borrow_mut();
        // The context's DPI names the window's scale: 96 DPI is scale 1.
        let mut dpi_x = 0.0;
        let mut dpi_y = 0.0;
        // SAFETY: a COM call on the live context through valid out pointers.
        unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
        let scale = match dpi_x / 96.0 {
            scale if scale.is_finite() && scale > 0.0 => scale,
            _ => 1.0,
        };
        let physical = PhysicalSize::new(
            (size.0 * scale).round().max(0.0) as u32,
            (size.1 * scale).round().max(0.0) as u32,
        );
        let resized = (physical, scale.to_bits());
        if state.resized != Some(resized) {
            if let Some(handle) = self.handle.borrow().as_ref() {
                handle.set_scale_factor(scale);
                handle.resize(physical);
            }
            state.resized = Some(resized);
        }
        self.track_host(dc, &mut state);
        // The newest delivered frame becomes what the next paint shows. A
        // device restart changes the generation: the old generation's content
        // is dropped first, so a failed hand-over never shows it.
        let frame = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(frame) = frame {
            match frame {
                WgpuFrame::Readback(frame) => {
                    if state
                        .bitmap
                        .as_ref()
                        .is_some_and(|cached| cached.generation != frame.generation)
                    {
                        state.bitmap = None;
                    }
                    // A readback frame means the worker presents through the
                    // CPU: a pool opened earlier is dead (the worker rebuilt
                    // it) and must not be redrawn.
                    state.shared = None;
                    if let Some(bitmap) = frame_bitmap(dc, &frame, scale) {
                        state.bitmap = Some(CachedBitmap {
                            bitmap,
                            generation: frame.generation,
                        });
                    }
                    let capture = state.capture.take_if(|(_, after)| frame.serial >= *after);
                    if let Some((path, _)) = capture {
                        capture_frame(&path, &frame);
                    }
                }
                WgpuFrame::Shared {
                    pool,
                    slot,
                    value,
                    size: frame_size,
                    ..
                } => {
                    // A capture needs pixels and a shared frame has none: a
                    // capture run presents through readback instead, so the
                    // frame can be dumped. One pool rebuild, once.
                    if state.capture.is_some() {
                        if !state.capture_shared_warned {
                            state.capture_shared_warned = true;
                            log::warn!(
                                "nsh-render-windows: a capture needs pixels, so this viewport \
                                 presents through CPU readback"
                            );
                        }
                        pool.reject(false);
                    } else {
                        // The previous generation's readback bitmap is stale
                        // once a shared frame arrives.
                        state.bitmap = None;
                        self.prepare_shared(dc, &mut state, &pool, slot, value, frame_size, scale);
                    }
                }
            }
        }
        // Paint the current content: the cached readback bitmap, or the shared
        // texture of the frame on screen. A shared frame is redrawn on every
        // paint because its slot stays checked out by the worker until a newer
        // frame replaces it.
        if let Some(cached) = &state.bitmap {
            draw_bitmap(dc, &cached.bitmap, size);
            return;
        }
        if let Some(snapshot) = state
            .shared
            .as_ref()
            .and_then(|open| open.snapshot.as_ref())
        {
            draw_bitmap(dc, &snapshot.bitmap, size);
        }
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name == "paused" {
            self.deliver(Pending::Continuous(
                !value.and_then(JsonValue::as_bool).unwrap_or(false),
            ));
        } else if name == "frameRate" {
            // The viewport's frame-rate cap (`None`: the domain-level
            // `WgpuOptions::frame_rate` fallback).
            let rate = value
                .and_then(JsonValue::as_f64)
                .map(|rate| rate.round() as u32)
                .filter(|rate| *rate >= 1);
            self.deliver(Pending::FrameRate(rate));
        }
        self.deliver(Pending::Update(SceneUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        }));
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        // The host's mouse events reach the view tree, not a native
        // component (`ComponentItem::hit` leaves them to the view), so the
        // TSX side forwards them back as one `pointer` command per event
        // and this converts them into the scene's input protocol.
        if name == "pointer" {
            let updates = pointer_updates(&mut self.pointer.borrow_mut(), args);
            for input in updates {
                self.deliver(Pending::Update(SceneUpdate::Input(RenderInput::Pointer(
                    input,
                ))));
            }
            return;
        }
        self.deliver(Pending::Update(SceneUpdate::Command {
            name: name.into(),
            args: args.clone(),
        }));
    }

    fn set_animated_number(&mut self, name: &str, value: f64) {
        self.deliver(Pending::Update(SceneUpdate::AnimatedNumber {
            name: name.into(),
            value,
        }));
    }

    fn set_animated_color(&mut self, name: &str, value: u32) {
        self.deliver(Pending::Update(SceneUpdate::AnimatedColor {
            name: name.into(),
            value,
        }));
    }

    fn wheel(&mut self, event: &Wheel) -> bool {
        self.deliver(Pending::Update(SceneUpdate::Input(RenderInput::Scroll {
            position: [event.x, event.y],
            delta: [event.dx, event.dy],
            precise: event.precise,
            modifiers: Modifiers {
                shift: event.shift,
                control: event.ctrl,
                alt: event.alt,
                // The wheel event carries no meta bit.
                meta: false,
            },
        })));
        true
    }
}

/// One device domain's clock: the thread that ticks its workers and the
/// paint signal that gates it.
struct ClockShared {
    /// Set false when the domain's last viewport dropped: the thread exits
    /// on its next turn.
    alive: AtomicBool,
    /// When any viewport of the domain last called `draw`: [`IDLE`] later
    /// the clock stops ticking.
    last_draw: Mutex<Option<Instant>>,
    /// Viewports sharing this clock.
    users: AtomicUsize,
}

/// The clocks of the process, by domain id.
static CLOCKS: OnceLock<Mutex<HashMap<u64, Arc<ClockShared>>>> = OnceLock::new();

/// The clock of `domain`, started on the first viewport that asks.
fn clock_for(domain: &WgpuDeviceDomain) -> Arc<ClockShared> {
    let clocks = CLOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut clocks = clocks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = clocks.get(&domain.id()) {
        shared.users.fetch_add(1, Ordering::Relaxed);
        return shared.clone();
    }
    let shared = Arc::new(ClockShared {
        alive: AtomicBool::new(true),
        last_draw: Mutex::new(None),
        users: AtomicUsize::new(1),
    });
    let thread_shared = shared.clone();
    let thread_domain = domain.clone();
    thread::Builder::new()
        .name(format!("nsh-render clock {}", domain.id()))
        .spawn(move || clock_loop(thread_domain, thread_shared))
        .expect("create the render clock thread");
    clocks.insert(domain.id(), shared.clone());
    shared
}

/// Gives back one viewport's share of the clock; the last one stops it.
fn release_clock(domain_id: u64, shared: &Arc<ClockShared>) {
    if shared.users.fetch_sub(1, Ordering::AcqRel) != 1 {
        return;
    }
    let Some(clocks) = CLOCKS.get() else {
        return;
    };
    // Under the lock `clock_for` takes, and only while no viewport
    // took the clock again meanwhile: a viewport made now starts one
    // of its own rather than sharing the one that is stopping.
    let mut clocks = clocks.lock().unwrap_or_else(|e| e.into_inner());
    if shared.users.load(Ordering::Acquire) == 0 {
        clocks.remove(&domain_id);
        shared.alive.store(false, Ordering::Release);
    }
}

/// Drives the domain's clock: paces on the compositor and ticks every
/// worker while a viewport of the domain paints.
fn clock_loop(domain: WgpuDeviceDomain, shared: Arc<ClockShared>) {
    let start = Instant::now();
    let mut previous = 0.0_f64;
    while shared.alive.load(Ordering::Acquire) {
        // SAFETY: `DwmFlush` takes no arguments and only waits for the
        // compositor's next frame; without a compositor (a locked or
        // session-0 desktop) it fails at once and the fallback paces a
        // frame at 60 Hz.
        if unsafe { DwmFlush() }.is_err() {
            thread::sleep(Duration::from_secs_f64(1.0 / 60.0));
        }
        let now = start.elapsed().as_secs_f64();
        let interval = now - previous;
        previous = now;
        let painting = shared
            .last_draw
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < IDLE);
        if painting {
            domain.tick(now, interval);
        }
    }
}

#[derive(Default)]
struct DrawState {
    /// The physical size and scale (in bits) last sent to the worker.
    resized: Option<(PhysicalSize, u32)>,
    /// The cached frame bitmap of the readback path.
    bitmap: Option<CachedBitmap>,
    /// The capture path and the frame serial to capture from, taken once
    /// written.
    capture: Option<(PathBuf, u64)>,
    /// The window's D3D11 device set, re-derived from the draw context: a
    /// device NSH replaced is a different one, and the pool opened on the old
    /// one goes with it.
    host: Option<HostDevices>,
    /// The shared pool currently open on the host, if shared frames flow.
    shared: Option<HostPool>,
    /// Warn-once latches.
    host_warned: bool,
    capture_shared_warned: bool,
}

struct CachedBitmap {
    bitmap: ID2D1Bitmap1,
    /// The device generation that produced the frame the bitmap holds.
    generation: u64,
}

/// The window's D3D11 device set, derived from the Direct2D device context it
/// draws with: the device that must sit on the worker's adapter, the
/// interfaces that open and synchronize shared resources on it, and its
/// identity, which tells a replaced device from the same one.
struct HostDevices {
    /// The D3D11 device's `IUnknown` pointer: COM identity compares equal only
    /// for the same object, so a device NSH replaced reads as a different one
    /// (an address reused by a new object is theoretically possible, and would
    /// only defer one re-handshake).
    identity: *mut std::ffi::c_void,
    /// The interfaces the shared path uses, before the device they came from:
    /// they must not outlive it.
    d3d1: ID3D11Device1,
    d3d5: ID3D11Device5,
    ctx4: ID3D11DeviceContext4,
    imm: ID3D11DeviceContext,
    /// The adapter both devices must share.
    luid: AdapterLuid,
    /// The device itself, which makes the window's frame snapshots and keeps
    /// the interfaces above alive.
    device: ID3D11Device,
}

/// One shared pool opened on the window's device.
struct HostPool {
    pool: Arc<SharedTexturePool>,
    /// The opened textures, one per worker slot.
    textures: [ID3D11Texture2D; 3],
    /// The worker signals this fence once a frame's writes are submitted.
    produced: ID3D11Fence,
    /// The host signals this one once a drawn frame left the shared texture.
    consumed: ID3D11Fence,
    /// The window's own copy of the newest frame, which is what later paints
    /// redraw: the shared slot behind it is free again as soon as the copy is
    /// submitted.
    snapshot: Option<Snapshot>,
}

/// The window's own copy of one shared frame and its Direct2D wrapper.
struct Snapshot {
    texture: ID3D11Texture2D,
    bitmap: ID2D1Bitmap1,
    size: PhysicalSize,
    /// The scale the wrapper's DPI was made with.
    scale: f32,
}

/// The window's D3D11 device set, derived from the context it draws with:
/// `dc` → its `ID2D1Device` → the DXGI device (which is the D3D11 device) →
/// the adapter both devices must sit on.
fn host_devices(dc: &ID2D1DeviceContext) -> Option<HostDevices> {
    // SAFETY: COM calls on the live context the window is drawing with.
    let device = unsafe { dc.GetDevice() }.ok()?;
    let device2: ID2D1Device2 = device.cast().ok()?;
    // SAFETY: a COM call on the live device.
    let dxgi = unsafe { device2.GetDxgiDevice() }.ok()?;
    let d3d: ID3D11Device = dxgi.cast().ok()?;
    let identity = d3d.cast::<IUnknown>().ok()?.as_raw();
    // SAFETY: a COM call on the live DXGI device.
    let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
    // SAFETY: a COM call on the live adapter.
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    let luid = AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);
    // SAFETY: a COM call on the live device.
    let imm = unsafe { d3d.GetImmediateContext() }.ok()?;
    let ctx4: ID3D11DeviceContext4 = imm.cast().ok()?;
    let d3d1: ID3D11Device1 = d3d.cast().ok()?;
    let d3d5: ID3D11Device5 = d3d.cast().ok()?;
    Some(HostDevices {
        identity,
        d3d1,
        d3d5,
        ctx4,
        imm,
        luid,
        device: d3d,
    })
}

/// Opens a worker pool on the window's device: the three textures and the two
/// fences, through the pool's NT handles.
///
/// A pool the window cannot open is rejected — `retry` when its own device is
/// plausibly in flux, so the worker rebuilds once more, and `false` when the
/// devices can never meet (another adapter) — and `None` comes back; the
/// worker then presents through CPU readback.
fn open_shared_pool(host: &HostDevices, pool: &Arc<SharedTexturePool>) -> Option<HostPool> {
    if pool.adapter_luid() != host.luid {
        log::warn!(
            "nsh-render-windows: the worker renders on adapter {:?}, the window on {:?}; \
             presenting through CPU readback",
            pool.adapter_luid(),
            host.luid
        );
        pool.reject(false);
        return None;
    }
    let Some(mut handles) = pool.take_handles() else {
        // The handles were taken once already: an earlier attempt opened the
        // pool or refused it, and this frame is late.
        return None;
    };
    let produced = match open_fence(host, handles.take_produced()) {
        Some(fence) => fence,
        None => {
            pool.reject(true);
            return None;
        }
    };
    let consumed = match open_fence(host, handles.take_consumed()) {
        Some(fence) => fence,
        None => {
            pool.reject(true);
            return None;
        }
    };
    let mut textures = Vec::with_capacity(3);
    for index in 0..3 {
        let handle = handles.take_texture(index);
        // SAFETY: `handle` is one of the pool's live shared-texture handles and
        // the device sits on the adapter that created it; a failed open does
        // not consume the handle, which is closed either way.
        let opened = unsafe { host.d3d1.OpenSharedResource1::<ID3D11Texture2D>(handle) };
        // SAFETY: a handle this call owns, closed once.
        unsafe { close_handle(handle) };
        match opened {
            Ok(texture) => textures.push(texture),
            Err(error) => {
                log::warn!(
                    "nsh-render-windows: cannot open a shared texture on the window's device: \
                     {error}; presenting through CPU readback"
                );
                pool.reject(true);
                return None;
            }
        }
    }
    let Ok([first, second, third]) = <[ID3D11Texture2D; 3]>::try_from(textures) else {
        return None;
    };
    pool.mark_accepted();
    log::info!(
        "nsh-render-windows: presenting {}x{} through a shared D3D12 texture",
        pool.size().width,
        pool.size().height
    );
    Some(HostPool {
        pool: pool.clone(),
        textures: [first, second, third],
        produced,
        consumed,
        snapshot: None,
    })
}

/// Opens one of the pool's shared fences on the window's device.
fn open_fence(host: &HostDevices, handle: HANDLE) -> Option<ID3D11Fence> {
    let mut fence: Option<ID3D11Fence> = None;
    // SAFETY: the handle is a live shared-fence handle of the pool and the
    // device sits on the adapter that created it; a failed open does not
    // consume the handle, which is closed either way.
    let opened = unsafe { host.d3d5.OpenSharedFence(handle, &mut fence) };
    // SAFETY: a handle this call owns, closed once.
    unsafe { close_handle(handle) };
    match opened {
        Ok(()) => fence,
        Err(error) => {
            log::warn!("nsh-render-windows: cannot open a shared frame fence: {error}");
            None
        }
    }
}

/// Closes one NT handle this component owns.
///
/// SAFETY: `handle` must be a live handle nobody closed yet — the pool's
/// export, or one taken from its handle record.
unsafe fn close_handle(handle: HANDLE) {
    if !handle.is_invalid() {
        let _ = unsafe { CloseHandle(handle) };
    }
}

/// Creates the window's own copy of a shared frame and its Direct2D wrapper.
///
/// The copy is what lets the worker reuse a slot at its next tick: nothing in
/// this window reads the shared texture after it, and a later paint redraws
/// this copy instead. One per frame size and scale, kept until either changes.
fn make_snapshot(
    host: &HostDevices,
    dc: &ID2D1DeviceContext,
    size: PhysicalSize,
    scale: f32,
) -> Option<Snapshot> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.width.max(1),
        Height: size.height.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        // The Direct2D wrapper reads it.
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: a valid descriptor and an out pointer to a local.
    if let Err(error) = unsafe { host.device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
        log::warn!("nsh-render-windows: cannot create the frame snapshot: {error}");
        return None;
    }
    let texture = texture?;
    let bitmap = bitmap_from_texture(dc, &texture, scale)?;
    Some(Snapshot {
        texture,
        bitmap,
        size,
        scale,
    })
}

/// Wraps one of the window's textures as a Direct2D draw source.
///
/// A bitmap made from a DXGI surface cannot be a Direct2D render target, and
/// the window only draws it, so `D2D1_BITMAP_OPTIONS_NONE` applies; its DPI is
/// the window's, so the physical-pixel texture covers `size` points.
fn bitmap_from_texture(
    dc: &ID2D1DeviceContext,
    texture: &ID3D11Texture2D,
    scale: f32,
) -> Option<ID2D1Bitmap1> {
    let surface: IDXGISurface = texture.cast().ok()?;
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: a COM call on the live context with a live surface and a
    // properties record it reads.
    match unsafe { dc.CreateBitmapFromDxgiSurface(&surface, Some(&properties)) } {
        Ok(bitmap) => Some(bitmap),
        Err(error) => {
            log::warn!("nsh-render-windows: cannot wrap a frame texture: {error}");
            None
        }
    }
}

/// Draws `bitmap` across the whole view: its DPI makes the physical-pixel
/// bitmap cover `size` points, and a frame of another size stretches until the
/// first frame at the new one arrives (the macOS layer's resize gravity does
/// the same).
fn draw_bitmap(dc: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, size: (f32, f32)) {
    let dest = D2D_RECT_F {
        left: 0.0,
        top: 0.0,
        right: size.0,
        bottom: size.1,
    };
    // SAFETY: a COM call on the live context with a live bitmap.
    unsafe {
        dc.DrawBitmap(
            bitmap,
            Some(&dest),
            1.0,
            D2D1_INTERPOLATION_MODE_LINEAR,
            None,
            None,
        );
    }
}

/// Builds the cached bitmap of one readback frame on the window's context.
///
/// The readback is tightly packed, non-premultiplied RGBA8 of an opaque
/// viewport, so the bitmap's `D2D1_ALPHA_MODE_IGNORE` treats it as opaque
/// regardless of the alpha bytes; its DPI is the window's (`96 * scale`),
/// so the physical-pixel bitmap covers `size` points.
fn frame_bitmap(dc: &ID2D1DeviceContext, frame: &RenderFrame, scale: f32) -> Option<ID2D1Bitmap1> {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        log::warn!(
            "nsh-render-windows: a frame of {} bytes does not fill {width}x{height} RGBA8",
            frame.pixels.len()
        );
        return None;
    }
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: a COM call on the live context nsh draws with.
    let bitmap = unsafe {
        dc.CreateBitmap(
            D2D_SIZE_U {
                width: frame.size.width,
                height: frame.size.height,
            },
            None,
            0,
            &properties,
        )
    };
    let bitmap = match bitmap {
        Ok(bitmap) => bitmap,
        Err(error) => {
            log::warn!("nsh-render-windows: cannot create the frame bitmap: {error}");
            return None;
        }
    };
    // SAFETY: the bitmap is `frame.size` of RGBA8 and the tightly packed
    // source holds exactly that many bytes.
    if let Err(error) =
        unsafe { bitmap.CopyFromMemory(None, frame.pixels.as_ptr().cast(), frame.size.width * 4) }
    {
        log::warn!("nsh-render-windows: cannot fill the frame bitmap: {error}");
        return None;
    }
    Some(bitmap)
}

/// What the mouse did between two `pointer` commands: where it last was,
/// which the scene's deltas come from, and the button a gesture runs for.
#[derive(Default)]
struct PointerTrack {
    at: Option<[f32; 2]>,
    /// The gesture's button. A right press starts one on its first move:
    /// the host opens the context menu instead of reporting a press for
    /// it, so no `down` comes.
    button: Option<PointerButton>,
}

/// The scene's input for one `pointer` command — `{ phase, x, y, button,
/// pressed, modifiers }`, where `button` is the button a `down`/`up`
/// belongs to, `pressed` the button still held during a `move` (the JS
/// `onMouseMove`'s `pressedButton`) and `modifiers` the JS `{shift,
/// control, alt, platform}` object. The events of a drag replay as the
/// scene's pointer phases, deltas included, so the TSX side keeps no
/// drag state at all.
fn pointer_updates(track: &mut PointerTrack, args: &JsonValue) -> Vec<PointerInput> {
    let Some(phase) = args.get("phase").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let number = |name: &str| args.get(name).and_then(JsonValue::as_f64);
    let (Some(x), Some(y)) = (number("x"), number("y")) else {
        return Vec::new();
    };
    let position = [x as f32, y as f32];
    let button = args
        .get("button")
        .and_then(JsonValue::as_str)
        .map(pointer_button);
    let held = args
        .get("pressed")
        .and_then(JsonValue::as_str)
        .map(pointer_button);
    let modifiers = pointer_modifiers(args.get("modifiers"));
    let delta = track
        .at
        .map_or([0.0; 2], |at| [position[0] - at[0], position[1] - at[1]]);
    let mut updates = Vec::new();
    match phase {
        "down" => {
            if let Some(button) = button {
                track.button = Some(button);
                updates.push(pointer(
                    PointerPhase::Down,
                    position,
                    [0.0; 2],
                    Some(button),
                    Some(button),
                    modifiers,
                ));
            }
        }
        // A move carries the button still held: the first one after a
        // press the host reports nothing for starts that button's gesture.
        "move" => {
            if let Some(held) = held {
                if track.button != Some(held) {
                    updates.push(pointer(
                        PointerPhase::Down,
                        position,
                        [0.0; 2],
                        Some(held),
                        Some(held),
                        modifiers,
                    ));
                    track.button = Some(held);
                }
                updates.push(pointer(
                    PointerPhase::Move,
                    position,
                    delta,
                    None,
                    Some(held),
                    modifiers,
                ));
            } else if track.button.take().is_some() {
                // The release went to a view that is not this one: the
                // drag cannot go on.
                updates.push(pointer(
                    PointerPhase::Cancel,
                    position,
                    [0.0; 2],
                    None,
                    None,
                    modifiers,
                ));
            }
        }
        "up" => {
            if let Some(button) = button {
                if track.button == Some(button) {
                    track.button = None;
                }
                updates.push(pointer(
                    PointerPhase::Up,
                    position,
                    delta,
                    Some(button),
                    None,
                    modifiers,
                ));
            }
        }
        "cancel" => {
            if track.button.take().is_some() {
                updates.push(pointer(
                    PointerPhase::Cancel,
                    position,
                    [0.0; 2],
                    None,
                    None,
                    modifiers,
                ));
            }
        }
        _ => {}
    }
    track.at = Some(position);
    updates
}

/// One scene pointer input: `button` is the button that changed and `held`
/// the one still down (its bit in `buttons`). The mouse reports no
/// pressure: a button down reads as 0.5, as the DOM's
/// `PointerEvent.pressure`.
fn pointer(
    phase: PointerPhase,
    position: [f32; 2],
    delta: [f32; 2],
    button: Option<PointerButton>,
    held: Option<PointerButton>,
    modifiers: Modifiers,
) -> PointerInput {
    let mut buttons = ButtonMask::NONE;
    if let Some(held) = held {
        buttons.insert(held);
    }
    PointerInput {
        phase,
        position,
        delta,
        button,
        buttons,
        modifiers,
        pointer: PointerId(0),
        device: PointerDevice::Mouse,
        pressure: if held.is_some() { 0.5 } else { 0.0 },
        tilt: [0.0, 0.0],
    }
}

/// The JS `{shift, control, alt, platform}` object as the scene's
/// modifiers.
fn pointer_modifiers(modifiers: Option<&JsonValue>) -> Modifiers {
    let held = |name: &str| {
        modifiers
            .and_then(|modifiers| modifiers.get(name))
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
    };
    Modifiers {
        shift: held("shift"),
        control: held("control"),
        alt: held("alt"),
        meta: held("platform"),
    }
}

/// The JS `MouseButton` name as the scene's button.
fn pointer_button(name: &str) -> PointerButton {
    match name {
        "right" => PointerButton::Right,
        "middle" => PointerButton::Middle,
        _ => PointerButton::Left,
    }
}

/// Writes one readback frame as a PNG at `path`: `RenderFrame.size` is in
/// physical pixels and `pixels` is tightly packed RGBA8.
fn capture_frame(path: &std::path::Path, frame: &RenderFrame) {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        log::warn!("nsh-render-windows: cannot capture a frame with no RGBA8 pixels");
        return;
    }
    let mut encoded = Vec::new();
    let encoded_result = (|| -> Result<(), png::EncodingError> {
        let mut encoder = png::Encoder::new(&mut encoded, frame.size.width, frame.size.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&frame.pixels)
    })();
    match encoded_result {
        Ok(()) => match std::fs::write(path, &encoded) {
            Ok(()) => log::info!("wrote the frame capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        Err(error) => log::warn!("cannot encode the frame capture as PNG: {error}"),
    }
}
