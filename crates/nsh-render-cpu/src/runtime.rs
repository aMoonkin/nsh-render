//! The software runtime, its per-view worker and the shared viewport state.

use std::{
    marker::PhantomData,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread,
};

use nsh_render_core::{
    EventSink, Frame, FrameOutlet, PhysicalSize, RenderError, RenderEvent, RenderFrame,
    RenderUpdate, TargetCompletion, Targets, protocol::codes,
};
use nsh_render_runtime::{RenderOptions, Runtime, ViewHandle};
use nsh_render_scene::{
    DrawId, Frame as DrawFrame, Pick, PickChannels, PickKind, PickResult, Scene, View,
    rect_for_pick_box, texel_for_pick,
};

use crate::raster;
use targets::write_pixels_into_target;

mod targets;

/// The bound on one view's pending updates, the same default the wgpu
/// backend's `WgpuOptions` uses.
const UPDATE_CAPACITY: usize = 4096;

/// A software render runtime: one worker thread per view, rasterising the
/// backend-neutral scene into CPU pixels.
///
/// The runtime is `Send + Sync` and clones share their domain identity and
/// their view list, so several views can be spawned from one runtime.
pub struct CpuRuntime<S> {
    inner: Arc<DomainInner>,
    /// The scene type only names what [`Runtime::spawn`] accepts; it is not
    /// stored, so the runtime stays `Send + Sync` for every scene.
    scene: PhantomData<fn() -> S>,
}

impl<S> Clone for CpuRuntime<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            scene: PhantomData,
        }
    }
}

impl<S> CpuRuntime<S> {
    /// Creates a runtime. The application's [`RenderOptions`] are accepted
    /// for interface parity with other backends; the software rasteriser
    /// always grants a sample count of 1
    /// (see [`Self::granted_sample_count`]).
    pub fn new(options: RenderOptions) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::new(DomainInner {
                id,
                options,
                views: Mutex::new(Vec::new()),
                rate_listeners: Mutex::new(Vec::new()),
            }),
            scene: PhantomData,
        }
    }

    /// The options the application requested.
    pub fn options(&self) -> RenderOptions {
        self.inner.options
    }

    /// The sample count this backend grants: always 1. A larger requested
    /// count is downgraded, because the software rasteriser has no
    /// multisampling and the contract has no backend-neutral capability
    /// negotiation yet.
    pub fn granted_sample_count(&self) -> u32 {
        1
    }
}

type FrameRateListener = Arc<dyn Fn() + Send + Sync>;

struct DomainInner {
    id: u64,
    options: RenderOptions,
    /// The views spawned from this runtime, weakly held: a dropped worker
    /// is not kept alive by the domain's clock.
    views: Mutex<Vec<std::sync::Weak<ViewControl>>>,
    rate_listeners: Mutex<Vec<(u64, FrameRateListener)>>,
}

impl DomainInner {
    fn notify_rate_changed(&self) {
        let listeners = self
            .rate_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, listener) in listeners.iter() {
            listener();
        }
    }

    /// The highest frame-rate cap among the visible views (`None`: one is
    /// uncapped or none is visible).
    fn max_frame_rate(&self) -> Option<u32> {
        let views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let mut max = None;
        for control in views.iter().filter_map(std::sync::Weak::upgrade) {
            let rate = control.frame_rate()?;
            max = Some(max.map_or(rate, |current: u32| current.max(rate)));
        }
        max
    }

    /// Notifies the listeners when the aggregate cap moved away from
    /// `before`.
    fn rate_changed(&self, before: Option<u32>) {
        if self.max_frame_rate() != before {
            self.notify_rate_changed();
        }
    }
}

impl<S: Scene + Send> CpuRuntime<S> {
    /// Starts one view's worker, rendering into the host's pool when
    /// `targets` is `Some` and presenting through `frames` otherwise.
    fn spawn_worker(
        &self,
        scene: S,
        frames: FrameOutlet,
        events: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> CpuHandle {
        let (tx, rx) = mpsc::sync_channel(UPDATE_CAPACITY);
        let control = Arc::new(ViewControl::new());
        control.set_channel(tx);
        let shutdown = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(true));
        let worker_control = control.clone();
        let worker_shutdown = shutdown.clone();
        let worker_dirty = dirty.clone();
        let worker_events = events.clone();
        let domain_id = self.inner.id;
        thread::Builder::new()
            .name(format!("nsh-render-cpu-{domain_id}"))
            .spawn(move || {
                Worker {
                    scene,
                    rx,
                    frames,
                    events: worker_events,
                    control: worker_control,
                    shutdown: worker_shutdown,
                    dirty: worker_dirty,
                    targets,
                    last_render_now: None,
                    frame: DrawFrame::new(),
                    next_pick_id: 0,
                }
                .run()
            })
            .expect("create the CPU render worker");
        {
            let mut views = self.inner.views.lock().unwrap_or_else(|e| e.into_inner());
            views.retain(|view| view.strong_count() > 0);
            views.push(Arc::downgrade(&control));
        }
        CpuHandle {
            control,
            shutdown,
            dirty,
            overloaded: Arc::new(AtomicBool::new(false)),
            events,
            inner: self.inner.clone(),
        }
    }
}

impl<S: Scene + Send> Runtime for CpuRuntime<S> {
    type Content = S;
    type Handle = CpuHandle;

    fn spawn(&self, scene: S, frames: FrameOutlet, events: EventSink) -> CpuHandle {
        self.spawn_worker(scene, frames, events, None)
    }

    fn spawn_with_targets(
        &self,
        scene: S,
        frames: FrameOutlet,
        events: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> CpuHandle {
        self.spawn_worker(scene, frames, events, targets)
    }

    fn id(&self) -> u64 {
        self.inner.id
    }

    fn tick(&self, now: f64, _interval: f64) {
        let views = self.inner.views.lock().unwrap_or_else(|e| e.into_inner());
        for control in views.iter().filter_map(std::sync::Weak::upgrade) {
            if control.visible() {
                control.send(WorkerMessage::Tick { now });
            }
        }
    }

    fn update_capacity(&self) -> usize {
        UPDATE_CAPACITY
    }

    fn max_frame_rate(&self) -> Option<u32> {
        self.inner.max_frame_rate()
    }

    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        self.inner
            .rate_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, listener));
        id
    }

    fn remove_frame_rate_listener(&self, id: u64) {
        self.inner
            .rate_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(listener, _)| *listener != id);
    }

    fn force_device_lost(&self) -> bool {
        // There is no device to lose.
        false
    }

    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: nsh_render_core::AdapterLuid) -> nsh_render_core::AdapterLuid {
        // Software rendering runs on no adapter; report the pin unchanged
        // so the caller's comparison sees nothing to degrade.
        luid
    }
}

/// One view's worker handle.
#[derive(Clone)]
pub struct CpuHandle {
    control: Arc<ViewControl>,
    shutdown: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    /// Whether the current channel-full episode already reported its one
    /// error.
    overloaded: Arc<AtomicBool>,
    events: EventSink,
    inner: Arc<DomainInner>,
}

impl CpuHandle {
    fn send(&self, message: WorkerMessage) {
        match self.control.try_send(message) {
            Ok(()) => self.overloaded.store(false, Ordering::Relaxed),
            Err(TrySendError::Full(_)) => {
                if !self.overloaded.swap(true, Ordering::Relaxed) {
                    (self.events)(RenderEvent::Error(RenderError::new(
                        codes::QUOTA_EXCEEDED,
                        "the CPU render worker channel is full; the update was dropped",
                    )));
                }
            }
            // The worker is gone: nothing left to report to.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

impl ViewHandle for CpuHandle {
    fn update(&self, update: RenderUpdate) {
        self.send(WorkerMessage::Update(update));
    }

    fn set_visible(&self, visible: bool) {
        let before = self.inner.max_frame_rate();
        self.control.set_visible(visible);
        if visible {
            self.dirty.store(true, Ordering::Release);
        }
        self.inner.rate_changed(before);
    }

    fn set_continuous(&self, continuous: bool) {
        self.control.set_continuous(continuous);
        if continuous {
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        let before = self.inner.max_frame_rate();
        self.control.set_frame_rate(rate);
        self.inner.rate_changed(before);
    }

    fn set_scale_factor(&self, scale: f32) {
        self.control.set_scale_factor(scale);
        // The scene sees the scale through `View`, so a change needs a
        // fresh frame just like a resize does.
        self.dirty.store(true, Ordering::Release);
    }

    fn resize(&self, size: PhysicalSize) {
        self.control.set_size(size);
        self.dirty.store(true, Ordering::Release);
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        // The flag is the truth; the wake only shortens a blocked wait.
        let _ = self.control.try_send(WorkerMessage::Wake);
    }
}

/// The viewport state shared by the handle and the worker.
///
/// Visibility, continuous mode, the frame-rate cap, the size and the scale
/// are state, not messages: the handle writes them and the worker (and the
/// domain's rate aggregate) read the same values.
pub(crate) struct ViewControl {
    visible: AtomicBool,
    continuous: AtomicBool,
    /// Frames per second; 0 is `None` (uncapped).
    frame_rate: AtomicU32,
    size: Mutex<PhysicalSize>,
    /// The logical-to-physical scale, as `f32` bits.
    scale_factor: AtomicU32,
    /// The worker's channel, so the domain can deliver ticks.
    tx: Mutex<Option<SyncSender<WorkerMessage>>>,
}

impl ViewControl {
    fn new() -> Self {
        Self {
            visible: AtomicBool::new(true),
            continuous: AtomicBool::new(false),
            frame_rate: AtomicU32::new(0),
            size: Mutex::new(PhysicalSize::new(1, 1)),
            scale_factor: AtomicU32::new(1.0_f32.to_bits()),
            tx: Mutex::new(None),
        }
    }

    fn set_channel(&self, tx: SyncSender<WorkerMessage>) {
        *self.tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    fn try_send(&self, message: WorkerMessage) -> Result<(), TrySendError<WorkerMessage>> {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        match tx.as_ref() {
            Some(tx) => tx.try_send(message),
            None => Err(TrySendError::Disconnected(message)),
        }
    }

    fn send(&self, message: WorkerMessage) {
        let _ = self.try_send(message);
    }

    fn visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    fn continuous(&self) -> bool {
        self.continuous.load(Ordering::Acquire)
    }

    fn set_continuous(&self, continuous: bool) {
        self.continuous.store(continuous, Ordering::Release);
    }

    fn frame_rate(&self) -> Option<u32> {
        match self.frame_rate.load(Ordering::Acquire) {
            0 => None,
            rate => Some(rate),
        }
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        self.frame_rate.store(rate.unwrap_or(0), Ordering::Release);
    }

    fn size(&self) -> PhysicalSize {
        *self.size.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_size(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    fn scale_factor(&self) -> f32 {
        f32::from_bits(self.scale_factor.load(Ordering::Relaxed))
    }

    fn set_scale_factor(&self, scale_factor: f32) {
        self.scale_factor
            .store(scale_factor.to_bits(), Ordering::Relaxed);
    }
}

enum WorkerMessage {
    Update(RenderUpdate),
    Tick {
        now: f64,
    },
    /// Wakes a blocked worker so it can notice the shutdown flag.
    Wake,
}

struct Worker<S> {
    scene: S,
    rx: Receiver<WorkerMessage>,
    frames: FrameOutlet,
    events: EventSink,
    control: Arc<ViewControl>,
    shutdown: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    /// The host's target pool in stage 2; `None` keeps stage 1's outlet.
    targets: Option<Arc<dyn Targets>>,
    last_render_now: Option<f64>,
    /// The one draw list this view reuses, so describing a frame does not
    /// allocate its lists anew every tick.
    frame: DrawFrame,
    /// The per-view counter each frame's pick ids are seeded from.
    next_pick_id: u64,
}

impl<S: Scene> Worker<S> {
    fn run(&mut self) {
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                return;
            }
            let Ok(message) = self.rx.recv() else {
                return;
            };
            let mut tick = None;
            self.apply(message, &mut tick);
            while let Ok(message) = self.rx.try_recv() {
                self.apply(message, &mut tick);
                if self.shutdown.load(Ordering::Acquire) {
                    return;
                }
            }
            if self.shutdown.load(Ordering::Acquire) {
                return;
            }
            if let Some(now) = tick {
                self.render(now);
            } else if self.dirty.load(Ordering::Acquire) && !self.drawable() {
                // A hidden or zero-sized view receives no tick, but an
                // update may have asked the scene for a pick. Ask it for
                // one frame here so the pick is answered `None` instead of
                // waiting for a view that may never be drawable.
                self.service_picks();
            }
        }
    }

    fn apply(&mut self, message: WorkerMessage, tick: &mut Option<f64>) {
        match message {
            WorkerMessage::Update(update) => {
                if let Err(error) = self.scene.update(update) {
                    (self.events)(RenderEvent::Error(error));
                }
                self.dirty.store(true, Ordering::Release);
            }
            WorkerMessage::Tick { now } => *tick = Some(now),
            WorkerMessage::Wake => {}
        }
    }

    /// Whether the view can deliver pixels: visible and not zero-sized.
    fn drawable(&self) -> bool {
        self.control.visible() && !self.control.size().is_empty()
    }

    /// Renders one frame for the tick at `now`, if the viewport is drawable,
    /// dirty or continuous, and its frame-rate cap allows it.
    ///
    /// A zero-sized view still asks the scene for one frame when dirty so
    /// every pick it records is answered `None`, then delivers no pixels.
    fn render(&mut self, now: f64) {
        // Stage 2: a host-owned pool replaces the worker's own outlet, so
        // the frame is written into the host's slot instead.
        if let Some(targets) = self.targets.clone() {
            self.render_host(now, &targets);
            return;
        }
        if !self.drawable() {
            if self.dirty.load(Ordering::Acquire) {
                self.service_picks();
            }
            return;
        }
        if !(self.dirty.load(Ordering::Acquire) || self.control.continuous()) {
            return;
        }
        if let Some(rate) = self.control.frame_rate() {
            let period = 1.0 / f64::from(rate);
            if self
                .last_render_now
                .is_some_and(|last| now + 1.0e-6 < last + period)
            {
                return;
            }
        }
        // Clear the flag before reading the size: a resize that lands after
        // this point sets it again and gets its own frame, while one that
        // landed before is covered by the size read below.
        self.dirty.store(false, Ordering::Release);
        let size = self.control.size();
        let view = View::new(size, self.control.scale_factor());
        // Reuse one draw list across frames; it arrives as empty as a
        // freshly constructed frame.
        let mut frame = std::mem::take(&mut self.frame);
        frame.clear_for_reuse();
        // The frame assigns the pick ids, from this view's own counter.
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            self.frame = frame;
            (self.events)(RenderEvent::Error(error));
            self.dirty.store(true, Ordering::Release);
            return;
        }
        self.next_pick_id += frame.picks().len() as u64;
        let pixels = raster::rasterize(&frame, size);
        if !frame.picks().is_empty() {
            // The pick buffers exist only for a frame that owes a pick, and
            // the colour pass above is the only other rasterisation. Every
            // channel a point pick requested is rasterised; ids are always
            // produced because they gate the auxiliary answers.
            let channels = requested_channels(&frame);
            let buffers = raster::rasterize_picks(&frame, size, channels);
            self.answer_picks(&frame, &view, Some(&buffers));
        }
        self.frame = frame;
        // The backend rebuilds no device: the outlet stamps the serial and
        // the default generation stands.
        self.frames
            .present(Frame::Readback(RenderFrame::new(pixels, size)));
        self.last_render_now = Some(now);
    }

    /// Renders one frame into the host's stage 2 pool, writing the
    /// rasterised pixels straight into the acquired slot's CPU mapping.
    ///
    /// The host's description — not the viewport's requested size — is the
    /// authority for the target's extent, and its granted format decides the
    /// channel order. An exhausted pool leaves the view dirty so the next
    /// tick retries. A target that is not mapped CPU pixels (or whose
    /// mapping is too small) is returned unused and the frame falls back to
    /// the stage 1 outlet, so a non-CPU host pool never fails.
    fn render_host(&mut self, now: f64, targets: &Arc<dyn Targets>) {
        let description = targets.description();
        if description.size.is_empty() {
            // A zero-sized host viewport shows nothing; no frame is owed.
            return;
        }
        if !(self.dirty.load(Ordering::Acquire) || self.control.continuous()) {
            return;
        }
        if let Some(rate) = self.control.frame_rate() {
            let period = 1.0 / f64::from(rate);
            if self
                .last_render_now
                .is_some_and(|last| now + 1.0e-6 < last + period)
            {
                return;
            }
        }
        let Some(mut target) = targets.acquire() else {
            // Every slot is still on screen. Keep the frame owed so the next
            // tick retries instead of dropping it.
            self.dirty.store(true, Ordering::Release);
            return;
        };
        // Clear the flag before building the frame: a resize that lands
        // after this point sets it again and gets its own frame.
        self.dirty.store(false, Ordering::Release);
        let size = target.size();
        let view = View::new(size, self.control.scale_factor());
        let mut frame = std::mem::take(&mut self.frame);
        frame.clear_for_reuse();
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            self.frame = frame;
            (self.events)(RenderEvent::Error(error));
            self.dirty.store(true, Ordering::Release);
            return;
        }
        self.next_pick_id += frame.picks().len() as u64;
        let pixels = raster::rasterize(&frame, size);
        if !frame.picks().is_empty() {
            // The pick buffers exist only for a frame that owes a pick; the
            // colour pass above is the only other rasterisation.
            let channels = requested_channels(&frame);
            let buffers = raster::rasterize_picks(&frame, size, channels);
            self.answer_picks(&frame, &view, Some(&buffers));
        }
        self.frame = frame;
        match write_pixels_into_target(&mut target, &pixels, description.format) {
            Ok(()) => {
                // The CPU renderer finished synchronously, so the slot is
                // ready the moment it returns.
                if let Err(error) = target.submit(TargetCompletion::ready(1)) {
                    (self.events)(RenderEvent::Error(error));
                }
            }
            Err(_) => {
                // Not a mapped-CPU slot (or too small): return it unused and
                // present through stage 1 so the frame is not lost.
                drop(target);
                self.frames
                    .present(Frame::Readback(RenderFrame::new(pixels, size)));
            }
        }
        self.last_render_now = Some(now);
    }

    /// Asks the scene for one frame a non-drawable view cannot render and
    /// answers every pick it records with `None`. No pixels are delivered.
    fn service_picks(&mut self) {
        self.dirty.store(false, Ordering::Release);
        let size = self.control.size();
        let view = View::new(size, self.control.scale_factor());
        let mut frame = std::mem::take(&mut self.frame);
        frame.clear_for_reuse();
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            self.frame = frame;
            (self.events)(RenderEvent::Error(error));
            self.dirty.store(true, Ordering::Release);
            return;
        }
        self.next_pick_id += frame.picks().len() as u64;
        self.answer_picks(&frame, &view, None);
        self.frame = frame;
    }

    /// Answers every pick the frame recorded, on the worker and before the
    /// frame is delivered. `buffers` is the frame's pick rasterisation, or
    /// `None` when the view could not draw one: every answer is then empty.
    fn answer_picks(
        &mut self,
        frame: &DrawFrame,
        view: &View,
        buffers: Option<&raster::PickBuffers>,
    ) {
        for pick in frame.picks() {
            self.scene.picked(answer_pick(pick, view, buffers));
        }
    }
}

/// The channels a frame's picks ask the rasteriser to produce.
fn requested_channels(frame: &DrawFrame) -> PickChannels {
    let mut channels = PickChannels::NONE;
    for pick in frame.picks() {
        if pick.kind.is_box() {
            // A box reads ids only; the auxiliary channels do not apply.
            channels.id = true;
        } else {
            channels = channels.union(pick.channels);
        }
    }
    channels
}

/// Builds one pick's answer from the pick buffers. The id is always sampled
/// first: it both answers the id channel and tells the auxiliary channels
/// whether a surface is there at all.
fn answer_pick(pick: &Pick, view: &View, buffers: Option<&raster::PickBuffers>) -> PickResult {
    let mut result = PickResult::for_pick(pick);
    let Some(buffers) = buffers else {
        return result;
    };
    match pick.kind {
        PickKind::Box { min, max } => {
            let Some(rect) = rect_for_pick_box(view.size, view.scale, min, max) else {
                return result;
            };
            let width = view.size.width as usize;
            let mut draws = Vec::new();
            for y in rect.origin[1]..rect.origin[1] + rect.size.height {
                for x in rect.origin[0]..rect.origin[0] + rect.size.width {
                    let index = y as usize * width + x as usize;
                    if let Some(raw) = buffers.ids.get(index).copied()
                        && raw != 0
                    {
                        draws.push(raw - 1);
                    }
                }
            }
            draws.sort_unstable();
            draws.dedup();
            result.draws = draws.into_iter().map(DrawId).collect();
        }
        PickKind::Point | PickKind::Hover => {
            let Some(origin) = texel_for_pick(view.size, view.scale, pick.position) else {
                return result;
            };
            let index = origin[1] as usize * view.size.width as usize + origin[0] as usize;
            match buffers.ids.get(index).copied() {
                // 0 is "nothing here"; a draw id of 0 is stored as 1.
                None | Some(0) => return result,
                Some(id) => {
                    if pick.channels.id {
                        result.draw = Some(DrawId(id - 1));
                    }
                }
            }
            if pick.channels.depth {
                result.depth = buffers
                    .depth
                    .as_ref()
                    .and_then(|values| values.get(index).copied());
            }
            if pick.channels.normal {
                result.normal = buffers
                    .normal
                    .as_ref()
                    .and_then(|values| values.get(index).copied());
            }
            if pick.channels.uv {
                result.uv = buffers
                    .uv
                    .as_ref()
                    .and_then(|values| values.get(index).copied());
            }
        }
    }
    result
}

#[cfg(test)]
mod tests;
