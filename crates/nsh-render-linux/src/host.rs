//! The NSH native-component host: source attachment, the GTK widget, frame
//! presentation, the frame clock and input wiring.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nsh_platform_linux::gtk4::{
    self as gtk, gdk,
    glib::{self, ControlFlow},
    prelude::*,
};
use nsh_platform_linux::{ComponentContext, NativeComponent};
use nsh_render_component::{
    CaptureRequest, HostProp,
    control::{DEFAULT_RENDER_SCALE, effective_scale, physical_size, render_scale},
    forward_event, gated_frame_sink,
};
use nsh_render_core::{
    AttachedView, FrameClock, FrameDelivery, FrameFormat, FrameKinds, FrameOutlet,
    MIN_TARGET_SLOTS, PhysicalSize, PresentMode, RenderEvent, RenderUpdate, Renderer, Targets,
    ViewBinding,
    protocol::{CaptureCommand, commands},
};
use serde_json::Value as JsonValue;

use crate::capabilities;
use crate::input::{self, InputHandle};
use crate::mailbox::Mailbox;
use crate::presenter::{self, MainThreadPresenter, PresenterCore};
use crate::targets::LinuxTargetPool;
use crate::widget::RenderWidget;

thread_local! {
    /// The live host states on the GTK main thread, by id: wake listeners
    /// and idle callbacks find one through its id, so no callback ever
    /// holds a raw pointer or a non-`Send` handle across threads.
    static HOSTS: RefCell<HashMap<u64, Weak<dyn HostWake>>> = RefCell::new(HashMap::new());
}

static NEXT_HOST_ID: AtomicU64 = AtomicU64::new(1);

/// What a queued main-context wake does for one host.
trait HostWake {
    fn wake(&self);
}

impl<S: Renderer> HostWake for RefCell<Shared<S>> {
    fn wake(&self) {
        let mut state = self.borrow_mut();
        state.update_visibility();
        state.arm_tick();
    }
}

/// Everything the widget's signals, the frame clock and the native-component
/// methods share on the GTK main thread.
struct Shared<S: Renderer> {
    widget: RenderWidget,
    source: Arc<S>,
    attached: AttachedView,
    core: Rc<RefCell<PresenterCore>>,
    input: InputHandle,
    /// The host-owned CPU-pixel pool for a stage 2 CPU source.
    targets: Option<LinuxTargetPool>,
    /// The source's wake-listener token for this view's host.
    wake_listener: Option<u64>,
    /// The thread-local registry key of this host's wake state.
    wake_id: u64,
    /// The thread-local registry key of this host's presenter.
    presenter_id: u64,
    /// The host state itself, weak so GTK callbacks never keep it alive.
    self_weak: Weak<RefCell<Shared<S>>>,
    driven: bool,
    render_scale: f32,
    logical_size: (f64, f64),
    display_scale: f64,
    last_resize: Option<(PhysicalSize, u32)>,
    reported_visible: bool,
    tick: Option<gtk::TickCallbackId>,
    last_tick: f64,
}

impl<S: Renderer> Shared<S> {
    fn update(&self, update: RenderUpdate) {
        if let Some(updates) = &self.attached.updates {
            updates(update);
        }
    }

    fn on_resized(&mut self, width: i32, height: i32, scale: f64) {
        self.logical_size = (f64::from(width.max(0)), f64::from(height.max(0)));
        self.display_scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self.apply_layout();
    }

    /// Recomputes the physical extent from the logical size, display scale
    /// and render scale and reports a changed extent to the source.
    fn apply_layout(&mut self) {
        let physical = physical_size(
            self.logical_size.0,
            self.logical_size.1,
            self.display_scale,
            self.render_scale,
        );
        let effective = effective_scale(self.display_scale, self.render_scale);
        let key = (physical, effective.to_bits());
        if self.last_resize == Some(key) {
            return;
        }
        self.last_resize = Some(key);
        // Rebuild the host-owned pool before the source hears the new size,
        // so its next acquire reports the new extent.
        if let Some(targets) = &self.targets
            && let Err(error) = targets.resize(physical)
        {
            let dmabuf = targets.is_dmabuf();
            if dmabuf {
                self.core.borrow_mut().reject_dmabuf_from_pool(error);
            } else {
                self.core.borrow().report(RenderEvent::Error(error));
            }
            targets.shutdown();
        }
        self.attached.view.set_scale_factor(effective);
        self.attached.view.resize(physical);
        self.update_visibility();
    }

    /// Reports whether the viewport is mapped, visible and non-empty to the
    /// source, cancelling held input and stopping the clock when it stops
    /// being visible, and re-arming the clock when it becomes visible.
    fn update_visibility(&mut self) {
        let mapped = self.widget.is_mapped() && self.widget.is_visible();
        let nonempty = self.last_resize.is_some_and(|(size, _)| !size.is_empty());
        let visible = mapped && nonempty;
        if visible == self.reported_visible {
            return;
        }
        self.reported_visible = visible;
        self.attached.view.set_visible(visible);
        if visible {
            self.arm_tick();
        } else {
            self.input.cancel_all();
            if let Some(tick) = self.tick.take() {
                tick.remove();
            }
            self.last_tick = 0.0;
        }
    }

    /// One GTK frame-clock tick. Driven sources are ticked while the widget
    /// is visible; a clean source (`needs_tick() == false`) stops the tick
    /// callback until a wake listener re-arms it.
    fn on_tick(&mut self, widget: &RenderWidget, clock: &gdk::FrameClock) -> ControlFlow {
        if !self.reported_visible || !widget.is_mapped() || !widget.is_visible() {
            self.last_tick = 0.0;
            return ControlFlow::Break;
        }
        if !self.source.needs_tick() {
            self.last_tick = 0.0;
            return ControlFlow::Break;
        }
        let frame_time = clock.frame_time();
        let now = frame_time.max(0) as f64 / 1_000_000.0;
        let interval = if self.last_tick > 0.0 {
            (now - self.last_tick).clamp(1e-4, 1.0)
        } else {
            let (refresh_interval, _) = clock.refresh_info(frame_time);
            let refreshed = refresh_interval.max(0) as f64 / 1_000_000.0;
            if refreshed > 0.0 {
                refreshed.clamp(1e-4, 1.0)
            } else {
                1.0 / 60.0
            }
        };
        self.last_tick = now;
        self.source.tick(now, interval);
        ControlFlow::Continue
    }

    /// Arms the frame clock's tick callback while a driven source's widget
    /// is visible. Idempotent; a no-op while paused or hidden.
    fn arm_tick(&mut self) {
        if !self.driven
            || self.tick.is_some()
            || !self.reported_visible
            || !self.widget.is_mapped()
            || !self.widget.is_visible()
        {
            return;
        }
        let weak = self.self_weak.clone();
        let id = self.widget.add_tick_callback(move |widget, clock| {
            let Some(shared) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            let mut state = shared.borrow_mut();
            let flow = state.on_tick(widget, clock);
            if matches!(flow, ControlFlow::Break) {
                // GTK removes a tick callback that returns Break; drop the
                // stale id so a wake can arm a fresh callback.
                state.tick = None;
            }
            flow
        });
        self.tick = Some(id);
    }
}

/// A sendable handle that schedules a wake-up on the GTK main context for one
/// host's [`Shared`] state.
///
/// Wake listeners are registered on the renderer and may run on any thread
/// (an update, resize, readback completion or device restart made the source
/// dirty again). They schedule an idle callback with `glib::idle_add_once`,
/// which never runs immediately even when called on the GTK thread, so a
/// wake cannot re-enter the host while it is ticking the source.
#[derive(Clone)]
struct MainThreadWake {
    id: u64,
    alive: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
}

impl MainThreadWake {
    fn new(id: u64, alive: Arc<AtomicBool>) -> Self {
        Self {
            id,
            alive,
            pending: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Schedules the host to re-check visibility and re-arm the frame clock.
    /// At most one idle callback is queued at a time.
    fn wake(&self) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let id = self.id;
        let pending = self.pending.clone();
        let _ = glib::idle_add_once(move || {
            pending.store(false, Ordering::Release);
            let host = HOSTS.with(|hosts| hosts.borrow().get(&id).and_then(Weak::upgrade));
            if let Some(host) = host {
                host.wake();
            }
        });
    }
}

fn register_host<S: Renderer>(shared: &Rc<RefCell<Shared<S>>>) -> u64 {
    let id = NEXT_HOST_ID.fetch_add(1, Ordering::Relaxed);
    let weak: Weak<RefCell<Shared<S>>> = Rc::downgrade(shared);
    let weak: Weak<dyn HostWake> = weak;
    HOSTS.with(|hosts| {
        hosts.borrow_mut().insert(id, weak);
    });
    id
}

fn unregister_host(id: u64) {
    HOSTS.with(|hosts| {
        hosts.borrow_mut().remove(&id);
    });
}

pub(crate) struct LinuxHost<S: Renderer> {
    shared: Rc<RefCell<Shared<S>>>,
    mailbox: Arc<Mailbox<FrameDelivery>>,
    alive: Arc<AtomicBool>,
}

impl<S: Renderer> LinuxHost<S> {
    pub(crate) fn new(context: ComponentContext, source: Arc<S>) -> Self {
        Self::with_emitter(move |name, data| context.emit(name, data), source)
    }

    fn with_emitter(
        emit: impl Fn(&str, JsonValue) + Send + Sync + 'static,
        source: Arc<S>,
    ) -> Self {
        let widget = RenderWidget::new();
        let capabilities = source.capabilities();
        let raw_hint = source.target_hint();
        let alive = Arc::new(AtomicBool::new(true));
        let event_sink = forward_event(emit);
        let reporter = source.reports_frame_stats();
        let uses_target_pool = capabilities.preferred == PresentMode::Readback && !reporter;
        // A CPU source's pixels are presented in the alpha its host-owned
        // pool grants; other frames follow the source declaration.
        let alpha = if uses_target_pool {
            raw_hint.alpha
        } else {
            capabilities.alpha
        };
        let hint = raw_hint.with_alpha(alpha);
        // Hint the source before attach: the display's preferred format and
        // modifier list let a zero-copy source render something GTK can
        // import without a format negotiation round-trip.
        let display = widget.display();
        let offers_dmabuf = capabilities.kinds.contains(FrameKinds::DMA_BUF);
        let dmabuf_format = offers_dmabuf
            .then(|| capabilities::preferred_dmabuf_format(&display, alpha))
            .flatten();
        let dmabuf_modifiers = dmabuf_format
            .map(|format| capabilities::supported_dmabuf_modifiers(&display, format, alpha))
            .unwrap_or_default();
        if offers_dmabuf {
            // Both SDR formats get their own display modifier list so a late
            // RGBA8 <-> BGRA8 fallback keeps the display's modifiers.
            for format in [FrameFormat::Rgba8, FrameFormat::Bgra8] {
                if capabilities::display_supports_dmabuf_format(&display, format, alpha) {
                    let modifiers =
                        capabilities::supported_dmabuf_modifiers(&display, format, alpha);
                    source.prefer_dmabuf_modifiers(format, &modifiers);
                }
            }
            if let Some(format) = dmabuf_format {
                source.prefer_target_format(format);
            }
        }
        let core = Rc::new(RefCell::new(PresenterCore::new(
            widget.clone(),
            event_sink.clone(),
            !reporter,
            alpha,
            CaptureRequest::from_env(),
        )));
        let presenter = MainThreadPresenter::new(&core, alive.clone());
        let presenter_id = presenter.id();
        let mailbox = Mailbox::new(
            move |delivery: FrameDelivery| presenter.present(delivery),
            |mailbox| {
                let mailbox = mailbox.clone();
                let _ = glib::idle_add_once(move || mailbox.flush());
            },
        );
        let frame_sink = gated_frame_sink(alive.clone(), {
            let mailbox = mailbox.clone();
            move |delivery: FrameDelivery| mailbox.post(delivery)
        });
        let source_credits = source.outlet_credits();
        let credits = if capabilities.kinds.contains(FrameKinds::DMA_BUF) {
            source_credits.max(MIN_TARGET_SLOTS)
        } else {
            source_credits
        };
        let outlet = FrameOutlet::with_credits(frame_sink, credits);
        // A CPU source (its portable readback declaration and no worker
        // statistics of its own) renders straight into the host's CPU-pixel
        // slots. A GPU source that offers DMA-BUF renders into host-owned
        // DMA-BUF slots when the display advertises a supported format and an
        // allocator is available; otherwise it stays on stage 1 (its own
        // pool).
        let targets = if offers_dmabuf {
            // A format advertised only with `DRM_FORMAT_MOD_INVALID` has an
            // empty modifier list; never build a DMA-BUF pool for it.
            if dmabuf_modifiers.is_empty() {
                None
            } else {
                capabilities::fourcc_for_format(hint.format).and_then(|_| {
                    dmabuf_format.and_then(|format| {
                        let fourcc =
                            capabilities::preferred_fourcc_for_format(&display, format, alpha)
                                .unwrap_or(capabilities::fourcc_for_format(format)?);
                        LinuxTargetPool::try_new_dmabuf(
                            hint,
                            format,
                            alpha,
                            fourcc,
                            &dmabuf_modifiers,
                            outlet.clone(),
                        )
                    })
                })
            }
        } else if uses_target_pool {
            Some(LinuxTargetPool::new(hint, outlet.clone()))
        } else {
            None
        };
        if let Some(pool) = &targets
            && pool.is_dmabuf()
        {
            let pool = pool.clone();
            core.borrow_mut()
                .set_dmabuf_rejection_listener(Arc::new(move || pool.shutdown()));
        }
        let binding_targets: Option<Arc<dyn Targets>> = targets
            .clone()
            .map(|pool| Arc::new(pool) as Arc<dyn Targets>);
        let attached = source.attach(ViewBinding {
            outlet,
            events: event_sink,
            // The real extent arrives with the widget's first allocation;
            // the attach carries a non-empty placeholder like the Windows
            // host's pre-attach binding.
            size: PhysicalSize::new(1, 1),
            scale: 1.0,
            targets: binding_targets,
        });
        core.borrow_mut().set_source_view(attached.view.clone());
        let input = input::attach(&widget, attached.updates.clone());
        let driven = matches!(source.clock(), FrameClock::Driven);
        let shared = Rc::new_cyclic(|weak| {
            RefCell::new(Shared {
                widget: widget.clone(),
                source,
                attached,
                core,
                input,
                targets,
                wake_listener: None,
                wake_id: 0,
                presenter_id,
                self_weak: weak.clone(),
                driven,
                render_scale: DEFAULT_RENDER_SCALE,
                logical_size: (0.0, 0.0),
                display_scale: 1.0,
                last_resize: None,
                reported_visible: true,
                tick: None,
                last_tick: 0.0,
            })
        });
        let wake_id = register_host(&shared);
        shared.borrow_mut().wake_id = wake_id;
        if driven {
            let wake = MainThreadWake::new(wake_id, alive.clone());
            let listener: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake.wake());
            let id = shared.borrow().source.add_wake_listener(listener);
            shared.borrow_mut().wake_listener = Some(id);
        }
        // Report the initial visibility (the widget is not mapped yet, so a
        // source sees the hidden state until the view actually maps).
        shared.borrow_mut().update_visibility();

        {
            let weak = Rc::downgrade(&shared);
            widget.set_on_resize(move |width, height, scale| {
                if let Some(shared) = weak.upgrade() {
                    shared.borrow_mut().on_resized(width, height, scale);
                }
            });
        }
        {
            let weak = Rc::downgrade(&shared);
            widget.connect_map(move |_widget| {
                if let Some(shared) = weak.upgrade() {
                    let mut state = shared.borrow_mut();
                    state.update_visibility();
                    state.arm_tick();
                }
            });
        }
        {
            let weak = Rc::downgrade(&shared);
            widget.connect_unmap(move |_widget| {
                if let Some(shared) = weak.upgrade() {
                    let mut state = shared.borrow_mut();
                    if let Some(tick) = state.tick.take() {
                        tick.remove();
                    }
                    state.last_tick = 0.0;
                    state.input.cancel_all();
                    state.update_visibility();
                }
            });
        }
        {
            let weak = Rc::downgrade(&shared);
            widget.connect_visible_notify(move |widget| {
                if let Some(shared) = weak.upgrade() {
                    let mut state = shared.borrow_mut();
                    state.update_visibility();
                    if widget.is_visible() {
                        state.arm_tick();
                    }
                }
            });
        }

        Self {
            shared,
            mailbox,
            alive,
        }
    }

    fn update(&self, update: RenderUpdate) {
        self.shared.borrow().update(update);
    }
}

impl<S: Renderer> Drop for LinuxHost<S> {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        // Pending deliveries are dropped rather than presented, releasing
        // their credits/slots with them.
        self.mailbox.shutdown();
        let shared = self.shared.clone();
        let previous_texture = {
            let mut state = shared.borrow_mut();
            if let Some(id) = state.wake_listener.take() {
                state.source.remove_wake_listener(id);
            }
            if let Some(tick) = state.tick.take() {
                tick.remove();
            }
            unregister_host(state.wake_id);
            presenter::unregister(state.presenter_id);
            state.input.shutdown();
            let previous = state.core.borrow_mut().clear();
            if let Some(targets) = &state.targets {
                targets.shutdown();
            }
            state.attached.view.shutdown();
            previous
        };
        // Drop the replaced texture only after the host and presenter
        // borrows are released; its finalizer may run the last delivery's
        // release hook.
        drop(previous_texture);
    }
}

impl<S: Renderer> NativeComponent for LinuxHost<S> {
    fn widget(&self) -> gtk::Widget {
        self.shared.borrow().widget.clone().upcast()
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        let mut state = self.shared.borrow_mut();
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => state.attached.view.set_continuous(!paused),
            HostProp::FrameRate(rate) => state.attached.view.set_frame_rate(rate),
            HostProp::RenderScale(scale) => {
                let scale = render_scale(scale);
                state.render_scale = scale;
                state.attached.view.set_render_scale(scale);
                state.core.borrow_mut().set_render_scale(scale);
                state.apply_layout();
            }
            HostProp::Unknown => {}
        }
        state.update(RenderUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        let state = self.shared.borrow();
        match name {
            commands::RESET => {
                state.attached.view.reset();
                return;
            }
            commands::RECOVER => {
                state.attached.view.recover();
                return;
            }
            commands::CAPTURE => {
                match CaptureCommand::parse(args) {
                    Ok(command) => {
                        state.core.borrow_mut().request_capture(command);
                        // A clean or paused viewport would never present the
                        // frame a capture waits for.
                        state.attached.view.request_frame();
                    }
                    Err(error) => state.core.borrow().report(RenderEvent::Error(error)),
                }
                return;
            }
            _ => {}
        }
        state.update(RenderUpdate::Command {
            name: name.into(),
            args: args.clone(),
        });
    }

    fn set_animated_number(&mut self, name: &str, value: f64) {
        self.update(RenderUpdate::AnimatedNumber {
            name: name.into(),
            value,
        });
    }

    fn set_animated_color(&mut self, name: &str, value: u32) {
        self.update(RenderUpdate::AnimatedColor {
            name: name.into(),
            value,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};

    use nsh_platform_linux::gtk4::{self as gtk, glib};
    use nsh_render_core::{
        Frame, RenderFrame, SourceCapabilities, SourceView, TargetCompletion, TargetHandle,
        protocol::events,
    };

    use super::*;

    type WakeListener = Arc<dyn Fn() + Send + Sync>;
    type ListenerList = Mutex<Vec<(u64, WakeListener)>>;

    struct CpuSource {
        targets: Mutex<Option<Arc<dyn Targets>>>,
        outlet: Mutex<Option<FrameOutlet>>,
        ticks: AtomicUsize,
        needs_tick: AtomicBool,
        clean_after_tick: bool,
        listeners: ListenerList,
        next_listener: AtomicU64,
    }

    impl CpuSource {
        fn new(clean_after_tick: bool) -> Self {
            Self {
                targets: Mutex::new(None),
                outlet: Mutex::new(None),
                ticks: AtomicUsize::new(0),
                needs_tick: AtomicBool::new(true),
                clean_after_tick,
                listeners: Mutex::new(Vec::new()),
                next_listener: AtomicU64::new(1),
            }
        }

        /// Marks the source dirty again and notifies its wake listeners, as
        /// an input update or a frame completion would.
        fn request_wake(&self) {
            self.needs_tick.store(true, Ordering::Release);
            let listeners: Vec<WakeListener> = self
                .listeners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(_, listener)| listener.clone())
                .collect();
            for listener in listeners {
                listener();
            }
        }
    }

    struct CpuView;

    impl SourceView for CpuView {
        fn set_visible(&self, _visible: bool) {}
        fn resize(&self, _size: PhysicalSize) {}
        fn shutdown(&self) {}
    }

    impl Renderer for CpuSource {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::default()
        }

        fn clock(&self) -> FrameClock {
            FrameClock::Driven
        }

        fn attach(&self, binding: ViewBinding) -> AttachedView {
            *self.targets.lock().unwrap_or_else(|e| e.into_inner()) = binding.targets.clone();
            *self.outlet.lock().unwrap_or_else(|e| e.into_inner()) = Some(binding.outlet.clone());
            AttachedView::new(Arc::new(CpuView))
        }

        fn needs_tick(&self) -> bool {
            self.needs_tick.load(Ordering::Acquire)
        }

        fn add_wake_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
            let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
            self.listeners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((id, listener));
            id
        }

        fn remove_wake_listener(&self, id: u64) {
            self.listeners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(listener_id, _)| *listener_id != id);
        }

        fn tick(&self, _now: f64, _interval: f64) {
            let Some(targets) = self
                .targets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            else {
                return;
            };
            let Some(mut target) = targets.acquire() else {
                return;
            };
            let size = target.size();
            let written = match target.handle() {
                TargetHandle::CpuPixels {
                    bytes,
                    padded_bytes_per_row,
                } => {
                    let width = size.width as usize;
                    let height = size.height as usize;
                    let tight = width.saturating_mul(4);
                    let stride = padded_bytes_per_row as usize;
                    if size.is_empty() || stride < tight || bytes.len() < stride * height {
                        false
                    } else {
                        for y in 0..height {
                            let row = &mut bytes[y * stride..y * stride + tight];
                            for pixel in row.as_chunks_mut::<4>().0 {
                                pixel.copy_from_slice(&[10, 20, 30, 255]);
                            }
                        }
                        true
                    }
                }
                _ => false,
            };
            if written {
                let _ = target.submit(TargetCompletion::ready(1));
            }
            self.ticks.fetch_add(1, Ordering::Relaxed);
            if self.clean_after_tick {
                self.needs_tick.store(false, Ordering::Release);
            }
        }
    }

    /// Pumps the GTK main loop until `done` holds or five seconds pass.
    fn pump_until(context: &glib::MainContext, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = context.iteration(false);
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Pumps the GTK main loop for `duration` without asserting progress.
    fn pump_for(context: &glib::MainContext, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            let _ = context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_host_attaches_a_cpu_target_pool_and_presents_its_frames() {
        crate::test_support::run(|| {
            let events = Arc::new(Mutex::new(Vec::<(String, JsonValue)>::new()));
            let source = Arc::new(CpuSource::new(false));
            let host = LinuxHost::with_emitter(
                {
                    let events = events.clone();
                    move |name: &str, data: JsonValue| {
                        events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((name.to_owned(), data));
                    }
                },
                source.clone(),
            );
            assert!(
                source
                    .targets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some(),
                "a CPU source receives the host-owned target pool"
            );
            let widget = host.widget();
            let window = gtk::Window::new();
            window.set_default_size(64, 48);
            window.set_child(Some(&widget));
            window.present();

            let context = glib::MainContext::default();
            assert!(
                pump_until(&context, || {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|(name, data)| {
                            name == events::FRAME_STATS && data["presentMode"] == "upload"
                        })
                }),
                "the host presented a frame"
            );
            let events = events.lock().unwrap_or_else(|e| e.into_inner());
            let (_, stats) = events
                .iter()
                .rev()
                .find(|(name, _)| name == events::FRAME_STATS)
                .expect("the host presented a frame");
            assert_eq!(stats["presentMode"], "upload");
            assert_eq!(stats["targetWidth"], 64);
            assert_eq!(stats["targetHeight"], 48);
            assert_eq!(stats["readbackBytes"], 64 * 48 * 4);
            assert!(
                source.ticks.load(Ordering::Relaxed) > 0,
                "the GTK frame clock ticked the driven source"
            );
            drop(events);
            drop(host);
            window.close();
        });
    }

    #[test]
    fn shutting_down_the_target_pool_keeps_the_host_alive_and_presents_readback_frames() {
        crate::test_support::run(|| {
            let events = Arc::new(Mutex::new(Vec::<(String, JsonValue)>::new()));
            let source = Arc::new(CpuSource::new(true));
            let host = LinuxHost::with_emitter(
                {
                    let events = events.clone();
                    move |name: &str, data: JsonValue| {
                        events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((name.to_owned(), data));
                    }
                },
                source.clone(),
            );
            let targets = host
                .shared
                .borrow()
                .targets
                .clone()
                .expect("the host owns a CPU target pool");
            targets.shutdown();
            assert!(
                host.alive.load(Ordering::Acquire),
                "shutting down the target pool must not flip the host's alive flag"
            );
            assert!(
                targets.acquire().is_none(),
                "a shut-down pool grants no slots"
            );
            let outlet = source
                .outlet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .expect("the source was attached to the host's outlet");
            let size = PhysicalSize::new(4, 2);
            outlet.present(Frame::Readback(RenderFrame::new(vec![0x7F; 32], size)));
            let context = glib::MainContext::default();
            assert!(
                pump_until(&context, || {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|(name, data)| {
                            name == events::FRAME_STATS && data["presentMode"] == "readback"
                        })
                }),
                "readback frames still present through the outlet after pool shutdown"
            );
            drop(host);
        });
    }

    #[test]
    fn a_clean_source_pauses_the_frame_clock_and_wakes_on_demand() {
        crate::test_support::run(|| {
            let events = Arc::new(Mutex::new(Vec::<(String, JsonValue)>::new()));
            let source = Arc::new(CpuSource::new(true));
            let host = LinuxHost::with_emitter(
                {
                    let events = events.clone();
                    move |name: &str, data: JsonValue| {
                        events
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((name.to_owned(), data));
                    }
                },
                source.clone(),
            );
            let widget = host.widget();
            let window = gtk::Window::new();
            window.set_default_size(64, 48);
            window.set_child(Some(&widget));
            window.present();

            let context = glib::MainContext::default();
            assert!(
                pump_until(&context, || {
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|(name, data)| {
                            name == events::FRAME_STATS && data["presentMode"] == "upload"
                        })
                }),
                "the first frame was presented"
            );
            // Let the callback return Break, then confirm the source stops
            // consuming ticks instead of keeping the frame clock awake.
            pump_for(&context, Duration::from_millis(150));
            let paused = source.ticks.load(Ordering::Relaxed);
            pump_for(&context, Duration::from_millis(150));
            assert_eq!(
                source.ticks.load(Ordering::Relaxed),
                paused,
                "a clean source stops the paused GTK frame clock"
            );

            source.request_wake();
            assert!(
                pump_until(&context, || {
                    source.ticks.load(Ordering::Relaxed) > paused
                }),
                "a wake listener resumes the parked frame clock"
            );
            drop(host);
            window.close();
        });
    }
}
