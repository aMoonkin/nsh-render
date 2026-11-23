//! Win32/Direct2D native-component registration and the Windows presenter
//! for nsh-render.
//!
//! Every frame arrives as an asynchronous CPU readback
//! (`PresentMode::Readback`): one full-frame pixel copy per frame, with the
//! worker's RGBA8 pixels becoming a cached `ID2D1Bitmap1` that
//! `NativeComponent::draw` draws into the view's bounds. A shared-texture
//! presenter that avoids the copy is follow-up work. Off Windows this
//! crate is empty.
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
    windows::Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR,
            ID2D1Bitmap1, ID2D1Device2, ID2D1DeviceContext,
        },
        Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
    },
    windows::core::Interface,
};
use nsh_render::{
    ButtonMask, FrameGate, Modifiers, PhysicalSize, PointerButton, PointerDevice, PointerId,
    PointerInput, PointerPhase, RenderFrame, RenderInput, SceneUpdate,
};
use nsh_render_wgpu::{
    AdapterLuid, RenderEvent, WgpuDeviceDomain, WgpuFrame, WgpuHandle, WgpuScene,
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
    latest: Arc<Mutex<Option<RenderFrame>>>,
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
        let latest: Arc<Mutex<Option<RenderFrame>>> = Arc::new(Mutex::new(None));
        let frame_sink = Arc::new({
            let context = context.clone();
            let alive = alive.clone();
            let latest = latest.clone();
            let gate = Mutex::new(FrameGate::default());
            move |frame: WgpuFrame| {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                let frame = match frame {
                    WgpuFrame::Readback(frame) => frame,
                    // The worker's targets produce a surface only on Apple
                    // platforms, where `WgpuFrame::Surface` exists; on
                    // Windows every frame is a readback.
                    #[cfg(target_vendor = "apple")]
                    WgpuFrame::Surface { .. } => {
                        log::warn!("nsh-render-windows: cannot present a surface frame");
                        return;
                    }
                };
                // A frame from a superseded device generation must never
                // reach the window: drop it at the sink.
                let current = gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .accept(frame.serial, frame.generation);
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
}

/// The LUID of the adapter the window's Direct2D context renders on: `dc`
/// → its `ID2D1Device` → the DXGI device → the adapter's descriptor.
/// `None` means the host's device is not discoverable as DXGI; the caller
/// then never pins and the shared-texture path stays off.
fn host_adapter_luid(dc: &ID2D1DeviceContext) -> Option<AdapterLuid> {
    // SAFETY: a COM call on the live context the window is drawing with.
    let device = unsafe { dc.GetDevice() }.ok()?;
    let device2: ID2D1Device2 = device.cast().ok()?;
    // SAFETY: a COM call on the live device.
    let dxgi = unsafe { device2.GetDxgiDevice() }.ok()?;
    // SAFETY: a COM call on the live DXGI device.
    let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
    // SAFETY: a COM call on the live adapter.
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    Some(AdapterLuid::new(
        desc.AdapterLuid.HighPart as u32,
        desc.AdapterLuid.LowPart,
    ))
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
        // The newest delivered frame becomes the cached bitmap. A device
        // restart changes the generation: drop the old generation's bitmap
        // before building the new frame's, so a failed build never shows
        // the old generation.
        let frame = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(frame) = frame {
            if state
                .bitmap
                .as_ref()
                .is_some_and(|cached| cached.generation != frame.generation)
            {
                state.bitmap = None;
            }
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
        let Some(cached) = &state.bitmap else {
            return;
        };
        let dest = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: size.0,
            bottom: size.1,
        };
        // SAFETY: a COM call on the live context with a live bitmap. After
        // a resize the old frame stretches across `size` until the worker's
        // first frame at the new size arrives (the macOS layer's resize
        // gravity does the same).
        unsafe {
            dc.DrawBitmap(
                &cached.bitmap,
                Some(&dest),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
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
    /// The cached frame bitmap.
    bitmap: Option<CachedBitmap>,
    /// The capture path and the frame serial to capture from, taken once
    /// written.
    capture: Option<(PathBuf, u64)>,
}

struct CachedBitmap {
    bitmap: ID2D1Bitmap1,
    /// The device generation that produced the frame the bitmap holds.
    generation: u64,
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
