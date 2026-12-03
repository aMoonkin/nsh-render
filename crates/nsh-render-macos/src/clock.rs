//! One display link per native render view: the platform half of the
//! frame clock.
//!
//! While its view shows, the link fires on every vsync of the view's
//! screen and drives a driven renderer's shared logical clock
//! ([`Renderer::tick`]), which de-duplicates the callbacks of one
//! vsync (every view on a display fires) and fans a single tick out to
//! its visible workers. A pushing source owns its loop instead: no link
//! is armed for it and it is never ticked. AppKit fires a view's link
//! only while the view's window shows on a screen; this module also reads
//! the window's visibility ahead of the link (ordered out, minimized, off
//! screen, occluded, a hidden app, a hidden or zero-sized view) and
//! reports it to the source ([`SourceView::set_visible`]), so an
//! invisible viewport receives no ticks and costs no wakeups, no
//! rendering and no GPU work. The link is rebuilt when the view's window
//! or screen changes and invalidated when the view goes away.
//!
//! `NSH_RENDER_FORCE_HIDDEN=<ticks>[,destroy]` makes a viewport report
//! itself hidden after every `<ticks>` fired link ticks and visible again
//! after as many, so a run can show rendering stop and resume. With
//! `,destroy` the domain's device is destroyed at the first forced hide,
//! exercising a hidden worker's recovery. Off by default.

use std::{
    cell::RefCell,
    collections::HashMap,
    ptr::NonNull,
    rc::{Rc, Weak as StdWeak},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use nsh_platform_macos::{
    objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::{Retained, Weak},
        runtime::{NSObject, ProtocolObject},
        sel,
    },
    objc2_app_kit::{
        NSApplication, NSApplicationDidHideNotification, NSApplicationDidUnhideNotification,
        NSScreen, NSWindow, NSWindowDidChangeOcclusionStateNotification,
        NSWindowDidChangeScreenNotification, NSWindowDidDeminiaturizeNotification,
        NSWindowDidMiniaturizeNotification, NSWindowOcclusionState, NSWindowWillCloseNotification,
    },
    objc2_foundation::{
        NSNotification, NSNotificationCenter, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes,
    },
};
use nsh_render_core::{FrameClock, Renderer, SourceView};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange};

use crate::view::NativeRenderView;

/// The type-erased clock operations a view's input and lifecycle callbacks
/// need. The view is one Objective-C class, so it cannot be generic over the
/// renderer; the clock itself is.
pub(crate) trait ClockControl {
    /// The view's window or superview changed.
    fn retarget(&self);
    /// The view's own visibility may have changed.
    fn update_visibility(&self);
}

/// What the display link and the notification blocks need from a clock.
/// They find it by id in the thread-local map, as blocks cannot carry the
/// generic `Rc`.
trait ClockWake {
    fn ticked(&self, link: &CADisplayLink);
    fn update_visibility(&self);
    fn retarget(&self);
    fn apply_rate(&self);
    fn apply_demand(&self);
}

impl<S: Renderer> ClockWake for RefCell<ClockState<S>> {
    fn ticked(&self, link: &CADisplayLink) {
        self.borrow_mut().ticked(link);
    }

    fn update_visibility(&self) {
        self.borrow_mut().update_visibility();
    }

    fn retarget(&self) {
        self.borrow_mut().retarget();
    }

    fn apply_rate(&self) {
        self.borrow_mut().apply_rate();
    }

    fn apply_demand(&self) {
        self.borrow_mut().apply_demand();
    }
}

thread_local! {
    /// The live clocks of this (main) thread, by id: the display link's
    /// target and the notification blocks find one by its id, as blocks
    /// cannot carry the generic `Rc`.
    static CLOCKS: RefCell<HashMap<u64, StdWeak<dyn ClockWake>>> = RefCell::default();
}

static NEXT_CLOCK_ID: AtomicU64 = AtomicU64::new(1);

/// The clock with `id`, if it still exists.
fn find(id: u64) -> Option<Rc<dyn ClockWake>> {
    CLOCKS.with(|clocks| clocks.borrow().get(&id).and_then(|weak| weak.upgrade()))
}

define_class!(
    /// The display link's target: ticks the clock with its id.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = u64]
    #[name = "NshRenderTicker"]
    struct RenderTicker;

    unsafe impl NSObjectProtocol for RenderTicker {}

    impl RenderTicker {
        #[unsafe(method(tick:))]
        fn tick(&self, link: &CADisplayLink) {
            match find(*self.ivars()) {
                Some(clock) => clock.ticked(link),
                None => link.invalidate(),
            }
        }
    }
);

/// The `NSH_RENDER_FORCE_HIDDEN` diagnostic's state.
struct ForceHidden {
    /// The number of fired link ticks between visibility flips.
    period: u64,
    /// Whether the first forced hide also destroys the domain's device.
    destroy: bool,
    /// Whether the viewport currently reports itself hidden.
    hidden: bool,
}

/// What a view's clock keeps: the link armed on it, the observation of its
/// window, and the visibility last reported to the source.
struct ClockState<S: Renderer> {
    id: u64,
    source: Arc<S>,
    /// The source's control channel for this view.
    target: Arc<dyn SourceView>,
    /// Whether the platform ticks this source: only a driven source gets a
    /// link, ticks and rate listeners.
    driven: bool,
    view: Weak<NativeRenderView>,
    mtm: MainThreadMarker,
    /// The armed link, and the (aggregate rate, screen's rate) it was
    /// armed with: it is re-armed when either changes.
    link: Option<Retained<CADisplayLink>>,
    armed: Option<(Option<u32>, isize)>,
    /// The window currently observed for lifecycle notifications.
    window: Option<Weak<NSWindow>>,
    /// The tokens of every registered notification observer.
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    /// What the platform reports: the view and its window are on screen.
    platform_visible: bool,
    /// What the source was last told (the platform's anded with the
    /// diagnostic's).
    reported: bool,
    force_hidden: Option<ForceHidden>,
    /// The link ticks fired so far (the diagnostic's clock).
    tick_count: u64,
    /// The id of this clock's frame-rate listener on the source.
    rate_listener: u64,
    /// The id of this clock's demand listener on the source.
    wake_listener: u64,
    /// Whether the link currently runs paused (the source is clean, so
    /// there is nothing to draw until a wake listener fires).
    paused: bool,
}

/// A view's frame clock. Lives on the main thread, in the view's ivars;
/// the component drops it before the source's view is shut down.
pub(crate) struct Clock<S: Renderer>(Rc<RefCell<ClockState<S>>>);

impl<S: Renderer> Clock<S> {
    /// Arms the frame clock of `view`'s source: observes the view's window
    /// and, for a driven source, runs the view's display link while the
    /// viewport shows.
    pub(crate) fn new(
        view: &Retained<NativeRenderView>,
        source: Arc<S>,
        target: Arc<dyn SourceView>,
    ) -> Self {
        let mtm = MainThreadMarker::new().expect("native components mount on the main thread");
        let id = NEXT_CLOCK_ID.fetch_add(1, Ordering::Relaxed);
        let state = Rc::new(RefCell::new(ClockState {
            id,
            driven: source.clock() == FrameClock::Driven,
            source,
            target,
            view: Weak::from_retained(view),
            mtm,
            link: None,
            armed: None,
            window: None,
            observers: Vec::new(),
            platform_visible: false,
            // Sources start visible: only a hide is ever reported.
            reported: true,
            force_hidden: ForceHidden::from_env(),
            tick_count: 0,
            rate_listener: 0,
            wake_listener: 0,
            paused: false,
        }));
        let wake: Rc<dyn ClockWake> = state.clone();
        CLOCKS.with(|clocks| clocks.borrow_mut().insert(id, Rc::downgrade(&wake)));
        // The source's aggregate rate can change on any thread (another
        // viewport applying its prop): re-arm this link on the main queue,
        // where the link lives. A pushing source is never ticked, so it has
        // no rate to listen to.
        let source = state.borrow().source.clone();
        if state.borrow().driven {
            let listener = Arc::new(move || {
                DispatchQueue::main().exec_async(move || {
                    if let Some(clock) = find(id) {
                        clock.apply_rate();
                    }
                });
            });
            state.borrow_mut().rate_listener = source.add_frame_rate_listener(listener);
            // The source went from clean to needing a tick (an update, a
            // resize, a scale change, a reset, a readback result or a
            // recovery): resume the link on the main queue, where it lives.
            // The callback runs on whichever thread made the change.
            let wake = Arc::new(move || {
                DispatchQueue::main().exec_async(move || {
                    if let Some(clock) = find(id) {
                        clock.apply_demand();
                    }
                });
            });
            state.borrow_mut().wake_listener = source.add_wake_listener(wake);
        }
        // The app hiding or showing changes every window's visibility.
        {
            let mut state = state.borrow_mut();
            let center = NSNotificationCenter::defaultCenter();
            // SAFETY: immutable AppKit notification-name constants.
            for name in unsafe {
                [
                    NSApplicationDidHideNotification,
                    NSApplicationDidUnhideNotification,
                ]
            } {
                let block = RcBlock::new(move |_: NonNull<NSNotification>| {
                    if let Some(clock) = find(id) {
                        clock.update_visibility();
                    }
                });
                // SAFETY: AppKit posts these on the main thread, where the
                // block runs (no queue: the state is read after it); the
                // token is removed when the clock drops.
                state.observers.push(unsafe {
                    center.addObserverForName_object_queue_usingBlock(
                        Some(name),
                        None,
                        None,
                        &block,
                    )
                });
            }
        }
        state.borrow_mut().retarget();
        Clock(state)
    }
}

impl<S: Renderer> ClockControl for Clock<S> {
    fn retarget(&self) {
        self.0.borrow_mut().retarget();
    }

    fn update_visibility(&self) {
        self.0.borrow_mut().update_visibility();
    }
}

impl<S: Renderer> Drop for Clock<S> {
    fn drop(&mut self) {
        let mut state = self.0.borrow_mut();
        state.invalidate_link();
        state.unobserve();
        if state.driven {
            state.source.remove_frame_rate_listener(state.rate_listener);
            state.source.remove_wake_listener(state.wake_listener);
        }
        let _ = CLOCKS.try_with(|clocks| clocks.borrow_mut().remove(&state.id));
    }
}

impl<S: Renderer> ClockState<S> {
    /// The display link fired: drive the source's logical clock with the
    /// vsync's timestamp and period, and run the diagnostic's schedule.
    fn ticked(&mut self, link: &CADisplayLink) {
        // A replaced link (the view changed window or screen) can still
        // fire once: one clock per viewport.
        let ours = self
            .link
            .as_ref()
            .is_some_and(|armed| std::ptr::eq(&**armed, link));
        if !ours {
            link.invalidate();
            return;
        }
        // A clean source has nothing to draw: pause until a wake listener
        // says otherwise. This also covers a callback already in flight
        // when the source went clean.
        self.apply_demand();
        if self.paused {
            return;
        }
        let now = link.timestamp();
        let interval = (link.targetTimestamp() - now).max(0.0);
        self.source.tick(now, interval);
        self.tick_count += 1;
        self.forced_hidden_step();
    }

    /// The `NSH_RENDER_FORCE_HIDDEN` diagnostic: every `period` fired
    /// ticks the reported visibility flips, so a run shows rendering stop
    /// (and the CPU drop) and resume. The link keeps firing — its
    /// lifecycle follows the platform's visibility, not the reported one.
    fn forced_hidden_step(&mut self) {
        let Some(force) = &mut self.force_hidden else {
            return;
        };
        if !self.tick_count.is_multiple_of(force.period) {
            return;
        }
        force.hidden = !force.hidden;
        let hidden = force.hidden;
        let destroy = force.destroy && hidden;
        if hidden {
            log::warn!(
                "NSH_RENDER_FORCE_HIDDEN: the viewport reports itself hidden (tick {})",
                self.tick_count
            );
            self.report();
            if destroy && self.driven && !DESTROYED.swap(true, Ordering::Relaxed) {
                log::warn!(
                    "NSH_RENDER_FORCE_HIDDEN: destroying the device while the viewport is hidden"
                );
                self.source.force_device_lost();
            }
        } else {
            log::warn!(
                "NSH_RENDER_FORCE_HIDDEN: the viewport reports itself visible again (tick {})",
                self.tick_count
            );
            self.report();
        }
    }

    /// Tells the source the visibility it should act on, when it changed:
    /// the platform's anded with the diagnostic's.
    fn report(&mut self) {
        let visible =
            self.platform_visible && !self.force_hidden.as_ref().is_some_and(|f| f.hidden);
        if self.reported == visible {
            return;
        }
        self.reported = visible;
        self.target.set_visible(visible);
        // Showing a viewport marks it dirty (the source owes its first
        // frame) and hides pause the link; re-read the demand now that the
        // visibility change is published.
        self.apply_demand();
    }

    /// Re-reads the platform's visibility of the view and applies it: arms
    /// or invalidates the link and reports a change to the source.
    fn update_visibility(&mut self) {
        let Some(view) = self.view.load() else {
            return;
        };
        let visible = platform_visible(&view, self.mtm);
        if self.platform_visible == visible {
            return;
        }
        self.platform_visible = visible;
        if visible {
            self.ensure_link(&view);
        } else {
            self.invalidate_link();
        }
        self.report();
    }

    /// The view's window or superview changed: observe the window (if
    /// any), re-arm the link for its screen, and re-read the visibility.
    fn retarget(&mut self) {
        let Some(view) = self.view.load() else {
            return;
        };
        self.observe_window(view.window());
        self.platform_visible = platform_visible(&view, self.mtm);
        // The screen (and its refresh rate) may have changed: arm afresh.
        self.invalidate_link();
        if self.platform_visible {
            self.ensure_link(&view);
        }
        self.report();
    }

    /// The source's aggregate frame-rate cap changed: re-arm the running
    /// link for it. An invisible viewport's link is armed afresh when it
    /// shows, so there is nothing to do for one.
    fn apply_rate(&mut self) {
        if self.link.is_none() {
            return;
        }
        let Some(view) = self.view.load() else {
            return;
        };
        self.ensure_link(&view);
    }

    /// Applies the source's demand to the running link: pause it while the
    /// source is clean, resume it as soon as a wake listener says work is
    /// owed again.
    ///
    /// Pausing re-reads the demand once more after `setPaused(true)`: a
    /// wake that raced the pause has already been dispatched to the main
    /// queue, but the double check keeps the window between the check and
    /// the pause from losing it.
    fn apply_demand(&mut self) {
        let Some(link) = self.link.as_ref() else {
            return;
        };
        // The forced-hidden diagnostic keeps its link firing: it flips the
        // reported visibility on a tick schedule, so pausing would freeze
        // the diagnostic itself.
        let demand = self.force_hidden.is_some() || self.source.needs_tick();
        if demand {
            if self.paused {
                link.setPaused(false);
                self.paused = false;
            }
            return;
        }
        if !self.paused {
            link.setPaused(true);
            self.paused = true;
        }
        if self.force_hidden.is_none() && self.source.needs_tick() {
            link.setPaused(false);
            self.paused = false;
        }
    }

    /// Arms the view's display link at the aggregate rate the source asks
    /// for on the view's screen, unless one already runs with exactly
    /// that. macOS 14's per-view link: it fires only while the view's
    /// window shows. A pushing source owns its loop: no link is armed.
    fn ensure_link(&mut self, view: &NativeRenderView) {
        if !self.driven {
            return;
        }
        let rate = self.source.max_frame_rate();
        let screen = screen_max(view, self.mtm);
        if self.link.is_some() && self.armed == Some((rate, screen)) {
            return;
        }
        self.invalidate_link();
        let ticker = RenderTicker::alloc(self.mtm).set_ivars(self.id);
        // SAFETY: NSObject's initializer.
        let ticker: Retained<RenderTicker> = unsafe { msg_send![super(ticker), init] };
        // SAFETY: `tick:` takes the display link, as the selector requires;
        // the link retains its target.
        let link = unsafe { view.displayLinkWithTarget_selector(&ticker, sel!(tick:)) };
        link.setPreferredFrameRateRange(frame_rate_range(rate, screen));
        // SAFETY: the main run loop exists while the app runs.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        log::info!(
            "frame clock armed for source {}: rate={rate:?} screen={screen} Hz",
            self.source.id()
        );
        self.armed = Some((rate, screen));
        self.paused = false;
        self.link = Some(link);
        // A freshly armed link follows the source's demand at once: a
        // viewport that shows while still clean stays quiet until woken.
        self.apply_demand();
    }

    /// Stops the link: an invisible viewport's link never fires again.
    fn invalidate_link(&mut self) {
        if let Some(link) = self.link.take() {
            link.invalidate();
        }
        self.armed = None;
        self.paused = false;
    }

    /// Observes the lifecycle notifications of the view's current window,
    /// replacing the previous window's observation.
    fn observe_window(&mut self, window: Option<Retained<NSWindow>>) {
        let same = match (&self.window, &window) {
            (Some(observed), Some(window)) => observed.load().as_ref() == Some(window),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.unobserve_window();
        self.window = window.as_ref().map(Weak::from_retained);
        let Some(window) = window else {
            return;
        };
        let id = self.id;
        let changed = RcBlock::new(move |_: NonNull<NSNotification>| {
            if let Some(clock) = find(id) {
                clock.update_visibility();
            }
        });
        let moved = RcBlock::new(move |_: NonNull<NSNotification>| {
            if let Some(clock) = find(id) {
                clock.retarget();
            }
        });
        // SAFETY: immutable AppKit notification-name constants.
        let (visibility, screen) = unsafe {
            (
                [
                    NSWindowDidChangeOcclusionStateNotification,
                    NSWindowDidMiniaturizeNotification,
                    NSWindowDidDeminiaturizeNotification,
                    NSWindowWillCloseNotification,
                ],
                [NSWindowDidChangeScreenNotification],
            )
        };
        let center = NSNotificationCenter::defaultCenter();
        let window = &*window;
        let mut add = |name, block: &RcBlock<dyn Fn(NonNull<NSNotification>)>| {
            // SAFETY: AppKit posts these on the main thread, where the
            // block runs (no queue: the state is read after it); the tokens
            // are removed on `unobserve`.
            self.observers.push(unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    Some(window),
                    None,
                    block,
                )
            });
        };
        for name in visibility {
            add(name, &changed);
        }
        for name in screen {
            add(name, &moved);
        }
    }

    /// Stops observing the view's window.
    fn unobserve_window(&mut self) {
        if self.window.take().is_none() {
            return;
        }
        let center = NSNotificationCenter::defaultCenter();
        // The window's observers are the trailing ones; the app-level
        // pair registered first stays.
        for observer in self.observers.drain(2..) {
            // SAFETY: an observer token of the default center.
            unsafe { center.removeObserver(observer.as_ref()) };
        }
    }

    /// Stops every observation.
    fn unobserve(&mut self) {
        self.window = None;
        let center = NSNotificationCenter::defaultCenter();
        for observer in self.observers.drain(..) {
            // SAFETY: an observer token of the default center.
            unsafe { center.removeObserver(observer.as_ref()) };
        }
    }
}

/// Whether the device destruction of `NSH_RENDER_FORCE_HIDDEN=...,destroy`
/// already fired: once per process, not once per viewport.
static DESTROYED: AtomicBool = AtomicBool::new(false);

impl ForceHidden {
    /// The diagnostic from the environment: `NSH_RENDER_FORCE_HIDDEN` is
    /// `<ticks>` or `<ticks>,destroy` (off when unset or malformed).
    fn from_env() -> Option<Self> {
        let value = std::env::var_os("NSH_RENDER_FORCE_HIDDEN")?;
        let Some(text) = value.to_str() else {
            log::warn!("ignoring NSH_RENDER_FORCE_HIDDEN: not valid UTF-8");
            return None;
        };
        let (ticks, destroy) = match text.split_once(',') {
            Some((ticks, "destroy")) => (ticks, true),
            Some(_) => {
                log::warn!(
                    "ignoring NSH_RENDER_FORCE_HIDDEN={text:?}: expected `<ticks>[,destroy]`"
                );
                return None;
            }
            None => (text, false),
        };
        match ticks.parse::<u64>() {
            Ok(period) if period >= 1 => Some(Self {
                period,
                destroy,
                hidden: false,
            }),
            _ => {
                log::warn!(
                    "ignoring NSH_RENDER_FORCE_HIDDEN={text:?}: `<ticks>` must be a positive integer"
                );
                None
            }
        }
    }
}

/// What the platform sees of the view now: it is not hidden, has an
/// extent, and its window is ordered in, the app is not hidden, the
/// window is not minimized, some of it is on a screen and some of it is
/// not occluded — AppKit's own conditions for firing a view's display
/// link, read ahead of the link.
fn platform_visible(view: &NativeRenderView, mtm: MainThreadMarker) -> bool {
    if view.isHiddenOrHasHiddenAncestor() {
        return false;
    }
    let size = view.bounds().size;
    if size.width <= 0.0 || size.height <= 0.0 {
        return false;
    }
    let Some(window) = view.window() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    window.isVisible()
        && !app.isHidden()
        && !window.isMiniaturized()
        && window.screen().is_some()
        && window
            .occlusionState()
            .contains(NSWindowOcclusionState::Visible)
}

/// The highest refresh rate of the screen the view's window is on (the
/// main screen while it is in no window), in Hz.
fn screen_max(view: &NativeRenderView, mtm: MainThreadMarker) -> isize {
    view.window()
        .and_then(|window| window.screen())
        .or_else(|| NSScreen::mainScreen(mtm))
        .map_or(60, |screen| screen.maximumFramesPerSecond())
        .max(1)
}

/// The frame rates the link asks for to run at `rate` Hz (`None`: the
/// screen's highest) on a screen of `max` Hz: `rate` within the screen's
/// as the preferred and the highest, and at least 80 Hz below it on a
/// faster screen (else the link may settle on 60) or the rate itself on a
/// slower one, so a request of 30 Hz is honored.
fn frame_rate_range(rate: Option<u32>, max: isize) -> CAFrameRateRange {
    let max = (max as f32).max(1.0);
    let preferred = rate.map_or(max, |rate| (rate as f32).clamp(1.0, max));
    CAFrameRateRange {
        minimum: preferred.min(80.0),
        maximum: preferred,
        preferred,
    }
}
