//! The NSH native-component host: source attachment, the GTK widget, frame
//! presentation, the frame clock and input wiring.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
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
    AttachedView, FrameClock, FrameDelivery, FrameOutlet, PhysicalSize, PresentMode, RenderEvent,
    RenderUpdate, Renderer, Targets, ViewBinding,
    protocol::{CaptureCommand, commands},
};
use serde_json::Value as JsonValue;

use crate::input::{self, InputState};
use crate::mailbox::Mailbox;
use crate::presenter::{MainThreadPresenter, PresenterCore};
use crate::targets::LinuxTargetPool;
use crate::widget::RenderWidget;

/// Everything the widget's signals, the frame clock and the native-component
/// methods share on the GTK main thread.
struct Shared<S: Renderer> {
    widget: RenderWidget,
    source: Arc<S>,
    attached: AttachedView,
    core: Rc<RefCell<PresenterCore>>,
    input: Rc<RefCell<InputState>>,
    /// The host-owned CPU-pixel pool for a stage 2 CPU source.
    targets: Option<LinuxTargetPool>,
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

    fn on_resized(&mut self, width: i32, height: i32, scale: i32) {
        self.logical_size = (f64::from(width.max(0)), f64::from(height.max(0)));
        self.display_scale = f64::from(scale.max(1));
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
        if let Some(targets) = &self.targets {
            targets.resize(physical);
        }
        self.attached.view.set_scale_factor(effective);
        self.attached.view.resize(physical);
        self.update_visibility();
    }

    /// Reports whether the viewport is mapped, visible and non-empty to the
    /// source, cancelling held input when it stops being visible.
    fn update_visibility(&mut self) {
        let mapped = self.widget.is_mapped() && self.widget.is_visible();
        let nonempty = self.last_resize.is_some_and(|(size, _)| !size.is_empty());
        let visible = mapped && nonempty;
        if visible == self.reported_visible {
            return;
        }
        self.reported_visible = visible;
        self.attached.view.set_visible(visible);
        if !visible {
            self.input.borrow_mut().cancel_all();
        }
    }

    /// One GTK frame-clock tick. Driven sources are ticked while the widget
    /// is visible; a clean source (`needs_tick() == false`) is skipped until
    /// its next wake makes it dirty.
    fn on_tick(&mut self, widget: &RenderWidget, clock: &gdk::FrameClock) -> ControlFlow {
        if !self.reported_visible || !widget.is_mapped() || !widget.is_visible() {
            return ControlFlow::Continue;
        }
        let frame_time = clock.frame_time();
        let now = frame_time.max(0) as f64 / 1_000_000.0;
        let interval = if self.last_tick > 0.0 {
            (now - self.last_tick).clamp(1e-4, 1.0)
        } else {
            1.0 / 60.0
        };
        self.last_tick = now;
        if self.source.needs_tick() {
            self.source.tick(now, interval);
        }
        ControlFlow::Continue
    }
}

/// Lazily arms the frame clock's tick callback while a driven source's
/// widget is mapped and visible.
fn ensure_tick<S: Renderer>(shared: &Rc<RefCell<Shared<S>>>, widget: &RenderWidget) {
    let should_arm = {
        let state = shared.borrow();
        state.driven && state.tick.is_none() && widget.is_mapped() && widget.is_visible()
    };
    if !should_arm {
        return;
    }
    let weak = Rc::downgrade(shared);
    let id = widget.add_tick_callback(move |widget, clock| {
        let Some(shared) = weak.upgrade() else {
            return ControlFlow::Break;
        };
        shared.borrow_mut().on_tick(widget, clock)
    });
    shared.borrow_mut().tick = Some(id);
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
        let alive = Arc::new(AtomicBool::new(true));
        let event_sink = forward_event(emit);
        let reporter = source.reports_frame_stats();
        let core = Rc::new(RefCell::new(PresenterCore::new(
            widget.clone(),
            event_sink.clone(),
            !reporter,
            capabilities.alpha,
            capabilities.format.bytes_per_texel(),
            CaptureRequest::from_env(),
        )));
        let presenter = MainThreadPresenter::new(&core, alive.clone());
        let mailbox = Mailbox::new(
            move |delivery: FrameDelivery| presenter.present(delivery),
            |mailbox| {
                let mailbox = mailbox.clone();
                glib::MainContext::default().invoke(move || mailbox.flush());
            },
        );
        let frame_sink = gated_frame_sink(alive.clone(), {
            let mailbox = mailbox.clone();
            move |delivery: FrameDelivery| mailbox.post(delivery)
        });
        let outlet = FrameOutlet::with_credits(frame_sink, source.outlet_credits());
        // A CPU source (its portable readback declaration and no worker
        // statistics of its own) renders straight into the host's CPU-pixel
        // slots; the wgpu worker keeps its own readback pool until a GPU
        // target backing (DMA-BUF) exists.
        let targets = (capabilities.preferred == PresentMode::Readback && !reporter).then(|| {
            LinuxTargetPool::new(
                source.target_hint(),
                capabilities,
                outlet.clone(),
                alive.clone(),
            )
        });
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
        let input = input::attach(&widget, attached.updates.clone());
        let driven = matches!(source.clock(), FrameClock::Driven);
        let shared = Rc::new(RefCell::new(Shared {
            widget: widget.clone(),
            source,
            attached,
            core,
            input,
            targets,
            driven,
            render_scale: DEFAULT_RENDER_SCALE,
            logical_size: (0.0, 0.0),
            display_scale: 1.0,
            last_resize: None,
            reported_visible: false,
            tick: None,
            last_tick: 0.0,
        }));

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
            widget.connect_map(move |widget| {
                if let Some(shared) = weak.upgrade() {
                    shared.borrow_mut().update_visibility();
                    ensure_tick(&shared, widget);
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
                    state.input.borrow_mut().cancel_all();
                    state.update_visibility();
                }
            });
        }
        {
            let weak = Rc::downgrade(&shared);
            widget.connect_visible_notify(move |widget| {
                if let Some(shared) = weak.upgrade() {
                    shared.borrow_mut().update_visibility();
                    if widget.is_visible() {
                        ensure_tick(&shared, widget);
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
        let mut state = shared.borrow_mut();
        if let Some(tick) = state.tick.take() {
            tick.remove();
        }
        state.input.borrow_mut().cancel_all();
        state.core.borrow_mut().clear();
        if let Some(targets) = &state.targets {
            targets.shutdown();
        }
        state.attached.view.shutdown();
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
        let state = self.shared.borrow_mut();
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
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};

    use nsh_platform_linux::gtk4::{self as gtk, glib};
    use nsh_render_core::{
        SourceCapabilities, SourceView, TargetCompletion, TargetHandle, protocol::events,
    };

    use super::*;

    #[derive(Default)]
    struct CpuSource {
        targets: Mutex<Option<Arc<dyn Targets>>>,
        ticks: AtomicUsize,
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
            AttachedView::new(Arc::new(CpuView))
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
        }
    }

    #[test]
    fn the_host_attaches_a_cpu_target_pool_and_presents_its_frames() {
        crate::test_support::run(|| {
            let events = Arc::new(Mutex::new(Vec::<(String, JsonValue)>::new()));
            let source = Arc::new(CpuSource::default());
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
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let _ = context.iteration(false);
                let done =
                    events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|(name, data)| {
                            name == events::FRAME_STATS && data["presentMode"] == "upload"
                        });
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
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
}
