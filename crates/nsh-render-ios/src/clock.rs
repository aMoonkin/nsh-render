//! One display link per native render view: the iOS half of the frame clock.
//!
//! While its view shows and the app is active, the link fires on every vsync
//! and drives a driven renderer's shared logical clock ([`Renderer::tick`]),
//! which de-duplicates the callbacks of one vsync and fans a single tick out
//! to its visible workers. A pushing source owns its loop instead: no link
//! is armed for it and it is never ticked.
//!
//! UIKit suspends display links once the app is in the background, but a
//! Metal worker can keep submitting until the first background notification
//! arrives unless the host reacts at once. This module observes the scene
//! and application lifecycle notifications and, on resign-active or
//! background, immediately pauses — invalidates — the link and reports the
//! viewport hidden through [`SourceView::set_visible`], so no GPU work is
//! submitted while backgrounded. It also reads the view's visibility ahead of
//! the link (hidden view or ancestor, zero extent, no window, hidden window,
//! inactive app) and reports it to the source, so an invisible viewport
//! receives no ticks and costs no wakeups, no rendering and no GPU work. The
//! link is re-armed when the view reappears and invalidated when the view
//! goes away.
//!
//! On an iPad with several scenes (or Mac Catalyst) a view follows its own
//! window scene's lifecycle rather than the application's: only notifications
//! whose object is that scene count while the view is in a scene-backed
//! window; application notifications count only while it is in no scene.
//!
//! The display link is created from the view's window screen when it has one
//! (so an external display ticks at its own rate), falling back to the main
//! screen's link before the view is in a window.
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
use nsh_render_core::{FrameClock, Renderer, SourceView};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, Weak},
    runtime::{NSObject, ProtocolObject},
    sel,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes,
};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange};
use objc2_ui_kit::{
    UIApplication, UIApplicationDidBecomeActiveNotification,
    UIApplicationDidEnterBackgroundNotification, UIApplicationState,
    UIApplicationWillEnterForegroundNotification, UIApplicationWillResignActiveNotification,
    UISceneActivationState, UISceneDidActivateNotification, UISceneDidEnterBackgroundNotification,
    UISceneWillDeactivateNotification, UISceneWillEnterForegroundNotification, UIScreen,
};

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
    fn apply_rate(&self);
    fn apply_demand(&self);
    fn set_lifecycle(&self, of_scene: bool, active: bool, note: NonNull<NSNotification>);
}

impl<S: Renderer> ClockWake for RefCell<ClockState<S>> {
    fn ticked(&self, link: &CADisplayLink) {
        clock_ticked(self, link);
    }

    fn apply_rate(&self) {
        clock_apply_rate(self);
    }

    fn apply_demand(&self) {
        clock_apply_demand(self);
    }

    fn set_lifecycle(&self, of_scene: bool, active: bool, note: NonNull<NSNotification>) {
        clock_set_lifecycle(self, of_scene, active, note);
    }
}

thread_local! {
    /// The live clocks of this (main) thread, by id: the display link's
    /// target and the notification blocks find one by its id, as blocks
    /// cannot carry the generic `Rc`. Weak so the display link retaining the
    /// ticker cannot keep the clock (and the source) alive.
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
    #[name = "NshRenderIosTicker"]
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

/// What a view's clock keeps: the link armed on it, the application
/// lifecycle observers, and the visibility last reported to the source.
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
    /// The tokens of every registered lifecycle notification observer.
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    /// Whether the application (and the scene delivering notifications) is
    /// active. Background or resign-active clears it.
    app_active: bool,
    /// What the platform reports: the view and its window are on screen and
    /// the app is active.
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
    /// Arms the frame clock of `view`'s source: observes the scene and
    /// application lifecycle and, for a driven source, runs a display link
    /// while the viewport shows and the app is active.
    pub(crate) fn new(
        view: &Retained<NativeRenderView>,
        source: Arc<S>,
        target: Arc<dyn SourceView>,
    ) -> Self {
        let mtm = MainThreadMarker::new().expect("native components mount on the main thread");
        let id = NEXT_CLOCK_ID.fetch_add(1, Ordering::Relaxed);
        let app_active = application_active(view.window().as_deref(), mtm);
        let state = Rc::new(RefCell::new(ClockState {
            id,
            driven: source.clock() == FrameClock::Driven,
            source,
            target,
            view: Weak::from_retained(view),
            mtm,
            link: None,
            armed: None,
            observers: Vec::new(),
            app_active,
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
        let (driven, source) = {
            let state = state.borrow();
            (state.driven, Arc::clone(&state.source))
        };
        if driven {
            let listener = Arc::new(move || {
                DispatchQueue::main().exec_async(move || {
                    if let Some(clock) = find(id) {
                        clock.apply_rate();
                    }
                });
            });
            let rate_listener = source.add_frame_rate_listener(listener);
            state.borrow_mut().rate_listener = rate_listener;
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
            let wake_listener = source.add_wake_listener(wake);
            state.borrow_mut().wake_listener = wake_listener;
        }
        // The app and its scene entering or leaving the active state change
        // every view's visibility; a resign/background pauses at once.
        {
            let mut state = state.borrow_mut();
            let center = NSNotificationCenter::defaultCenter();
            // SAFETY: immutable UIKit notification-name constants. Active
            // notifications resume only on did-become-active; resigning,
            // deactivating, entering the background and the "will" return
            // notifications all keep the viewport paused until it is active
            // again.
            for (name, of_scene, active) in unsafe {
                [
                    (UISceneDidActivateNotification, true, true),
                    (UISceneWillDeactivateNotification, true, false),
                    (UISceneDidEnterBackgroundNotification, true, false),
                    (UISceneWillEnterForegroundNotification, true, false),
                    (UIApplicationDidBecomeActiveNotification, false, true),
                    (UIApplicationWillResignActiveNotification, false, false),
                    (UIApplicationDidEnterBackgroundNotification, false, false),
                    (UIApplicationWillEnterForegroundNotification, false, false),
                ]
            } {
                let block = RcBlock::new(move |note: NonNull<NSNotification>| {
                    if let Some(clock) = find(id) {
                        clock.set_lifecycle(of_scene, active, note);
                    }
                });
                // SAFETY: UIKit posts these on the main thread, where the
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
        clock_retarget(&state);
        Clock(state)
    }
}

impl<S: Renderer> ClockControl for Clock<S> {
    fn retarget(&self) {
        clock_retarget(&self.0);
    }

    fn update_visibility(&self) {
        clock_update_visibility(&self.0);
    }
}

impl<S: Renderer> Drop for Clock<S> {
    fn drop(&mut self) {
        let (driven, source, rate_listener, wake_listener, id) = {
            let mut state = self.0.borrow_mut();
            state.invalidate_link();
            state.unobserve();
            (
                state.driven,
                Arc::clone(&state.source),
                state.rate_listener,
                state.wake_listener,
                state.id,
            )
        };
        if driven {
            source.remove_frame_rate_listener(rate_listener);
            source.remove_wake_listener(wake_listener);
        }
        let _ = CLOCKS.try_with(|clocks| clocks.borrow_mut().remove(&id));
    }
}

/// Whether the clock's link is exactly `link`.
fn is_our_link<S: Renderer>(cell: &RefCell<ClockState<S>>, link: &CADisplayLink) -> bool {
    cell.borrow()
        .link
        .as_ref()
        .is_some_and(|armed| std::ptr::eq(&**armed, link))
}

/// The app-active state a view should start from: its scene's when it is in
/// one, the application's otherwise.
fn application_active(window: Option<&objc2_ui_kit::UIWindow>, mtm: MainThreadMarker) -> bool {
    match window.and_then(|window| window.windowScene()) {
        Some(scene) => scene.activationState() == UISceneActivationState::ForegroundActive,
        None => {
            UIApplication::sharedApplication(mtm).applicationState() == UIApplicationState::Active
        }
    }
}

/// The display link fired: drive the source's logical clock with the vsync's
/// timestamp and period, and run the diagnostic's schedule.
fn clock_ticked<S: Renderer>(cell: &RefCell<ClockState<S>>, link: &CADisplayLink) {
    // A replaced link (the view changed screen or rate) can still fire
    // once: one clock per viewport.
    if !is_our_link(cell, link) {
        link.invalidate();
        return;
    }
    // A clean source has nothing to draw: pause until a wake listener says
    // otherwise. This also covers a callback already in flight when the
    // source went clean.
    clock_apply_demand(cell);
    if !is_our_link(cell, link) {
        link.invalidate();
        return;
    }
    let (source, now, interval) = {
        let state = cell.borrow();
        if state.paused {
            return;
        }
        let now = link.timestamp();
        let interval = (link.targetTimestamp() - now).max(0.0);
        (Arc::clone(&state.source), now, interval)
    };
    // No `ClockState` borrow is held across the source callback: a source
    // that re-enters the clock (resize, visibility change) must not panic.
    source.tick(now, interval);
    cell.borrow_mut().tick_count += 1;
    clock_forced_hidden_step(cell);
}

/// The `NSH_RENDER_FORCE_HIDDEN` diagnostic: every `period` fired ticks
/// the reported visibility flips, so a run shows rendering stop (and the
/// CPU drop) and resume. The link keeps firing — its lifecycle follows
/// the platform's visibility, not the reported one.
fn clock_forced_hidden_step<S: Renderer>(cell: &RefCell<ClockState<S>>) {
    enum Flip {
        Hidden { tick: u64, destroy: bool },
        Visible { tick: u64 },
    }
    let flip = {
        let mut state = cell.borrow_mut();
        let tick = state.tick_count;
        let Some(force) = &mut state.force_hidden else {
            return;
        };
        if !tick.is_multiple_of(force.period) {
            return;
        }
        force.hidden = !force.hidden;
        if force.hidden {
            Flip::Hidden {
                tick,
                destroy: force.destroy,
            }
        } else {
            Flip::Visible { tick }
        }
    };
    match flip {
        Flip::Hidden { tick, destroy } => {
            log::warn!("NSH_RENDER_FORCE_HIDDEN: the viewport reports itself hidden (tick {tick})");
            clock_publish_report(cell);
            if destroy {
                let (driven, source) = {
                    let state = cell.borrow();
                    (state.driven, Arc::clone(&state.source))
                };
                if driven && !DESTROYED.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "NSH_RENDER_FORCE_HIDDEN: destroying the device while the viewport is hidden"
                    );
                    source.force_device_lost();
                }
            }
        }
        Flip::Visible { tick } => {
            log::warn!(
                "NSH_RENDER_FORCE_HIDDEN: the viewport reports itself visible again (tick {tick})"
            );
            clock_publish_report(cell);
        }
    }
}

/// Tells the source the visibility it should act on, when it changed: the
/// platform's anded with the diagnostic's. The callback runs without any
/// `ClockState` borrow held.
fn clock_publish_report<S: Renderer>(cell: &RefCell<ClockState<S>>) {
    let visible = {
        let mut state = cell.borrow_mut();
        let visible =
            state.platform_visible && !state.force_hidden.as_ref().is_some_and(|f| f.hidden);
        if state.reported == visible {
            return;
        }
        state.reported = visible;
        visible
    };
    let target = {
        let state = cell.borrow();
        Arc::clone(&state.target)
    };
    target.set_visible(visible);
    // Showing a viewport marks it dirty (the source owes its first frame)
    // and hides pause the link; re-read the demand now that the visibility
    // change is published.
    clock_apply_demand(cell);
}

/// Re-reads the platform's visibility of the view and applies it: arms or
/// invalidates the link and reports a change to the source.
fn clock_update_visibility<S: Renderer>(cell: &RefCell<ClockState<S>>) {
    let (view, app_active) = {
        let state = cell.borrow();
        (state.view.load(), state.app_active)
    };
    let Some(view) = view else {
        return;
    };
    let visible = platform_visible(&view, app_active);
    {
        let mut state = cell.borrow_mut();
        if state.platform_visible == visible {
            return;
        }
        state.platform_visible = visible;
        if !visible {
            state.invalidate_link();
        }
    }
    if visible {
        clock_ensure_link(cell, &view);
    }
    clock_publish_report(cell);
}

/// The application or the view's scene became active or inactive.
fn clock_set_app_active<S: Renderer>(cell: &RefCell<ClockState<S>>, active: bool) {
    let changed = {
        let mut state = cell.borrow_mut();
        if state.app_active == active {
            false
        } else {
            state.app_active = active;
            true
        }
    };
    if changed {
        clock_update_visibility(cell);
    }
}

/// A lifecycle notification arrived: apply it only when it belongs to the
/// view's own scene (when it has one) or to the application (when it has no
/// scene).
fn clock_set_lifecycle<S: Renderer>(
    cell: &RefCell<ClockState<S>>,
    of_scene: bool,
    active: bool,
    note: NonNull<NSNotification>,
) {
    let view = cell.borrow().view.load();
    let Some(view) = view else {
        return;
    };
    let own_scene = view.window().and_then(|window| window.windowScene());
    // SAFETY: UIKit delivers a live notification for the duration of the
    // block call.
    let note = unsafe { note.as_ref() };
    let ours = match &own_scene {
        Some(scene) => {
            of_scene
                && note.object().is_some_and(|object| {
                    std::ptr::addr_eq(Retained::as_ptr(scene), Retained::as_ptr(&object))
                })
        }
        // The application's notifications are the fallback only while the
        // view is in no scene; another scene's are always ignored.
        None => !of_scene,
    };
    if ours {
        clock_set_app_active(cell, active);
    }
}

/// The view's window or superview changed: refresh the app-active state from
/// its scene (or the application), re-arm the link for the new screen and
/// re-read the visibility.
fn clock_retarget<S: Renderer>(cell: &RefCell<ClockState<S>>) {
    let (view, mtm) = {
        let state = cell.borrow();
        (state.view.load(), state.mtm)
    };
    let Some(view) = view else {
        return;
    };
    let app_active = application_active(view.window().as_deref(), mtm);
    let visible = platform_visible(&view, app_active);
    {
        let mut state = cell.borrow_mut();
        state.app_active = app_active;
        state.platform_visible = visible;
        state.invalidate_link();
    }
    if visible {
        clock_ensure_link(cell, &view);
    }
    clock_publish_report(cell);
}

/// The source's aggregate frame-rate cap changed: re-arm the running link
/// for it. An invisible viewport's link is armed afresh when it shows, so
/// there is nothing to do for one.
fn clock_apply_rate<S: Renderer>(cell: &RefCell<ClockState<S>>) {
    let view = {
        let state = cell.borrow();
        if state.link.is_none() {
            return;
        }
        state.view.load()
    };
    let Some(view) = view else {
        return;
    };
    clock_ensure_link(cell, &view);
}

/// Applies the source's demand to the running link: pause it while the
/// source is clean, resume it as soon as a wake listener says work is owed
/// again.
///
/// Pausing re-reads the demand once more after `setPaused(true)`: a wake
/// that raced the pause has already been dispatched to the main queue, but
/// the double check keeps the window between the check and the pause from
/// losing it. Source callbacks run without a `ClockState` borrow held.
fn clock_apply_demand<S: Renderer>(cell: &RefCell<ClockState<S>>) {
    let (source, force_hidden, linked) = {
        let state = cell.borrow();
        (
            Arc::clone(&state.source),
            state.force_hidden.is_some(),
            state.link.is_some(),
        )
    };
    if !linked {
        return;
    }
    let demand = force_hidden || source.needs_tick();
    {
        let mut state = cell.borrow_mut();
        let Some(link) = state.link.as_ref() else {
            return;
        };
        if demand {
            if state.paused {
                link.setPaused(false);
                state.paused = false;
            }
            return;
        }
        if !state.paused {
            link.setPaused(true);
            state.paused = true;
        }
    }
    let still_forced = cell.borrow().force_hidden.is_some();
    if !still_forced && source.needs_tick() {
        let mut state = cell.borrow_mut();
        if state.force_hidden.is_none()
            && state.paused
            && let Some(link) = state.link.as_ref()
        {
            link.setPaused(false);
            state.paused = false;
        }
    }
}

/// Arms a display link at the aggregate rate the source asks for on the
/// view's screen, unless one already runs with exactly that. A pushing
/// source owns its loop: no link is armed.
fn clock_ensure_link<S: Renderer>(cell: &RefCell<ClockState<S>>, view: &NativeRenderView) {
    let (source, mtm, id) = {
        let state = cell.borrow();
        if !state.driven {
            return;
        }
        (Arc::clone(&state.source), state.mtm, state.id)
    };
    let rate = source.max_frame_rate();
    let screen = screen_max(view, mtm);
    {
        let mut state = cell.borrow_mut();
        if state.link.is_some() && state.armed == Some((rate, screen)) {
            return;
        }
        state.invalidate_link();
    }
    let ticker = RenderTicker::alloc(mtm).set_ivars(id);
    // SAFETY: NSObject's initializer.
    let ticker: Retained<RenderTicker> = unsafe { msg_send![super(ticker), init] };
    // Prefer the view's own screen's display link so an external display
    // ticks at its own rate; before the view is in a window, use the main
    // screen's link.
    let link = match view.window() {
        Some(window) => {
            // SAFETY: `tick:` takes the display link, as the selector
            // requires; the link retains its target.
            match unsafe {
                window
                    .screen()
                    .displayLinkWithTarget_selector(&ticker, sel!(tick:))
            } {
                Some(link) => link,
                // SAFETY: as above; the main screen's fallback.
                None => unsafe {
                    CADisplayLink::displayLinkWithTarget_selector(&ticker, sel!(tick:))
                },
            }
        }
        // SAFETY: `tick:` takes the display link, as the selector requires;
        // the link retains its target.
        None => unsafe { CADisplayLink::displayLinkWithTarget_selector(&ticker, sel!(tick:)) },
    };
    link.setPreferredFrameRateRange(frame_rate_range(rate, screen));
    // SAFETY: the main run loop exists while the app runs.
    unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
    log::info!(
        "frame clock armed for source {}: rate={rate:?} screen={screen} Hz",
        source.id()
    );
    {
        let mut state = cell.borrow_mut();
        state.armed = Some((rate, screen));
        state.paused = false;
        state.link = Some(link);
    }
    // A freshly armed link follows the source's demand at once: a viewport
    // that shows while still clean stays quiet until woken.
    clock_apply_demand(cell);
}

impl<S: Renderer> ClockState<S> {
    /// Stops the link: an invisible viewport's link never fires again.
    fn invalidate_link(&mut self) {
        if let Some(link) = self.link.take() {
            link.invalidate();
        }
        self.armed = None;
        self.paused = false;
    }

    /// Stops every observation.
    fn unobserve(&mut self) {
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

/// What the platform sees of the view now: the app is active, the view and
/// its ancestors are not hidden, it has an extent, it is in a window and
/// that window is not hidden.
fn platform_visible(view: &NativeRenderView, app_active: bool) -> bool {
    if !app_active || view.isHidden() {
        return false;
    }
    let mut ancestor = view.superview();
    while let Some(parent) = ancestor {
        if parent.isHidden() {
            return false;
        }
        ancestor = parent.superview();
    }
    let size = view.bounds().size;
    if size.width <= 0.0 || size.height <= 0.0 {
        return false;
    }
    let Some(window) = view.window() else {
        return false;
    };
    !window.isHidden()
}

/// The highest refresh rate of the screen the view's window is on (the
/// main screen while it is in no window), in Hz.
#[allow(deprecated)]
fn screen_max(view: &NativeRenderView, mtm: MainThreadMarker) -> isize {
    view.window()
        .map(|window| window.screen().maximumFramesPerSecond())
        .unwrap_or_else(|| UIScreen::mainScreen(mtm).maximumFramesPerSecond())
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
