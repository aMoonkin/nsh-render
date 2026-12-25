//! The NSH native-component host: source, presenter and UIKit view wiring.

use std::rc::Rc;
use std::sync::{Arc, atomic::Ordering};

use dispatch2::DispatchQueue;
use nsh_platform_ios::{ComponentContext, NativeComponent};
use nsh_render_apple::RetainedSurface;
use nsh_render_apple::mailbox::CoalescingMailbox;
use nsh_render_apple::targets::AppleTargetPool;
use nsh_render_component::{CaptureRequest, HostProp, forward_event, gated_frame_sink};
use nsh_render_core::{
    AlphaMode, AttachedView, ColorSpace, FrameDelivery, FrameOutlet, RenderEvent, RenderUpdate,
    Renderer, Targets, ViewBinding,
    protocol::{CaptureCommand, commands},
};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, msg_send, rc::Retained, runtime::AnyObject, sel,
};
use objc2_core_foundation::CGRect;
use objc2_quartz_core::{CALayer, kCAGravityResize};
use objc2_ui_kit::UIView;
use serde_json::Value as JsonValue;

use crate::clock;
use crate::presenter::{MainThreadPresenter, quiet};
use crate::view::{NativeRenderView, extent, resize};

/// One delivery queued for the main queue, with the surface it shows kept
/// alive for as long as the delivery exists.
struct QueuedDelivery {
    delivery: FrameDelivery,
    /// Dropped after the delivery, so the surface outlives the presentation.
    retained: Option<RetainedSurface>,
}

/// Configures the layer's HDR range without strongly linking the iOS 26-only
/// dynamic-range constants.
///
/// On iOS 26+ the layer supports `preferredDynamicRange`; the constants are
/// resolved dynamically so older systems can still load the binary. On
/// iOS 17-18 (and Mac Catalyst) the layer instead supports `wantsExtendedDynamicRangeContent`.
fn set_dynamic_range(layer: &CALayer, wants_hdr: bool) {
    // SAFETY: `respondsToSelector:` on a live CALayer on the main thread.
    let has_dynamic_range: bool =
        unsafe { msg_send![layer, respondsToSelector: sel!(setPreferredDynamicRange:)] };
    if has_dynamic_range {
        let symbol = if wants_hdr {
            c"CADynamicRangeHigh"
        } else {
            c"CADynamicRangeStandard"
        };
        // SAFETY: looking up a framework constant in the loaded images.
        let slot = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
        if !slot.is_null() {
            // SAFETY: the symbol is an `NSString * const` global; reading it
            // yields the object pointer.
            let value = unsafe { *slot.cast::<*const AnyObject>() };
            if !value.is_null() {
                // SAFETY: the selector above confirmed support and `value` is
                // the framework's immutable CADynamicRange constant.
                let _: () = unsafe { msg_send![layer, setPreferredDynamicRange: value] };
                return;
            }
        }
    }
    // SAFETY: `respondsToSelector:` on a live CALayer on the main thread.
    let has_extended: bool =
        unsafe { msg_send![layer, respondsToSelector: sel!(setWantsExtendedDynamicRangeContent:)] };
    if has_extended {
        // SAFETY: the selector above confirmed the BOOL setter on this layer.
        let _: () = unsafe { msg_send![layer, setWantsExtendedDynamicRangeContent: wants_hdr] };
    }
}

/// The iOS native component: one UIKit render view attached to a source.
pub struct IosHost {
    view: Retained<NativeRenderView>,
    attached: AttachedView,
    presenter: MainThreadPresenter,
    /// The host-owned slots a stage 2 source renders into; torn down with
    /// the host so a late acquire hands out nothing.
    targets: AppleTargetPool,
    /// Queued frames waiting for the main queue; drained on drop, so a
    /// torn-down component releases every delivery (and its slot) at once.
    mailbox: Arc<CoalescingMailbox<QueuedDelivery>>,
}

impl IosHost {
    pub(crate) fn new<S: Renderer>(context: ComponentContext, source: Arc<S>) -> Self {
        let mtm = MainThreadMarker::new().expect("native components mount on the main thread");
        // SAFETY: UIView's designated initializer; the dynamic dispatch runs
        // the overridden `initWithFrame:`, which sets the ivars and configures
        // the view (multi-touch and its gesture recognizers).
        let view: Retained<NativeRenderView> =
            unsafe { msg_send![NativeRenderView::alloc(mtm), initWithFrame: CGRect::ZERO] };
        // The source's granted presentation decides how the layer
        // composites: an opaque viewport lets the window server skip what
        // is behind it, a premultiplied one composites over it, and an HDR
        // target asks the layer for extended-range content so its values
        // reach the display unmapped.
        let capabilities = source.capabilities();
        let layer = view.layer();
        quiet(|| {
            // SAFETY: an immutable Core Animation constant.
            layer.setContentsGravity(unsafe { kCAGravityResize });
            layer.setOpaque(capabilities.alpha == AlphaMode::Opaque);
            set_dynamic_range(&layer, capabilities.color_space == ColorSpace::Hdr);
        });

        let event_sink = forward_event({
            let context = context.clone();
            move |name, data| context.emit(name, data)
        });
        // A worker-backed source reports its own statistics once per
        // presented frame; only a source that says it does not depends on
        // the presenter for them. Emitting from both paths is the
        // duplicate the worker used to pay three times per frame.
        let reports_stats = !source.reports_frame_stats();
        let presenter = MainThreadPresenter::new(
            &view,
            event_sink.clone(),
            reports_stats,
            capabilities.format.bytes_per_texel(),
            capabilities.alpha,
        );
        // The worker posts the newest frame and returns at once; the main
        // queue drains it. A synchronous hop would block the worker (and
        // abort when the caller already owns the main queue).
        let mailbox = CoalescingMailbox::new(
            {
                let presenter = presenter.clone();
                move |queued: QueuedDelivery| {
                    presenter.clone().present(queued.delivery, queued.retained)
                }
            },
            |mailbox| {
                let mailbox = mailbox.clone();
                DispatchQueue::main().exec_async(move || mailbox.flush());
            },
        );
        let frame_sink = gated_frame_sink(presenter.alive.clone(), {
            let mailbox = mailbox.clone();
            move |delivery: FrameDelivery| {
                // Retain the surface before returning, so a pool rebuild
                // on resize or device loss can never free a surface whose
                // delivery is still queued.
                // SAFETY: `SharedSurface` guarantees its pointer is a live
                // `IOSurfaceRef` for the duration of this `frame_sink` call.
                let retained = unsafe { RetainedSurface::of(&delivery.frame) };
                mailbox.post(QueuedDelivery { delivery, retained });
            }
        });
        let (size, scale) = extent(&view);
        // The outlet's credits are the depth of the pool the backend
        // builds, so a pushing source's backpressure matches it.
        let outlet = FrameOutlet::with_credits(frame_sink, source.outlet_credits());
        // The pool submits through a clone of the view's outlet, so a
        // target takes the same serial order and ledger as a stage 1 frame.
        let targets = AppleTargetPool::new(
            source.target_hint(),
            capabilities,
            size,
            outlet.clone(),
            presenter.alive.clone(),
        );
        let binding_targets: Arc<dyn Targets> = Arc::new(targets.clone());
        let attached = source.attach(ViewBinding {
            outlet,
            events: event_sink,
            size,
            scale,
            targets: Some(binding_targets),
        });
        view.ivars().view.replace(Some(attached.view.clone()));
        view.ivars().targets.replace(Some(targets.clone()));
        view.ivars().updates.replace(attached.updates.clone());
        // The view's display link drives a driven source's clock while the
        // viewport shows; dropped before the source's view is shut down.
        view.ivars().clock.replace(Some(Rc::new(clock::Clock::new(
            &view,
            source,
            attached.view.clone(),
        ))));
        view.ivars().capture.replace(CaptureRequest::from_env());
        // The first layout sees the extent the source was attached with;
        // keep the layer's scale in step with it and avoid a duplicate
        // resize notification.
        let layer = view.layer();
        let contents_scale = f64::from(scale);
        quiet(|| layer.setContentsScale(contents_scale));
        view.ivars().last_extent.set(Some((size, scale)));
        Self {
            view,
            attached,
            presenter,
            targets,
            mailbox,
        }
    }
}

impl Drop for IosHost {
    fn drop(&mut self) {
        self.presenter.alive.store(false, Ordering::Release);
        // No later acquire hands out a slot, and a target submitted while
        // the host tears down is released instead of presented.
        self.targets.shutdown();
        // A frame still queued for the main queue is dropped, not
        // presented: its surface retention and its target slot are
        // released with it, and a worker waiting on a delivery cannot
        // deadlock.
        self.mailbox.shutdown();
        // The view's clock, callbacks and gesture recognizers go next:
        // nothing they own can reach the source after this.
        self.view.detach();
        // Detach the source last, so a worker waiting for a mailbox
        // delivery or target slot is released before shutdown.
        self.attached.view.shutdown();
    }
}

impl NativeComponent for IosHost {
    fn view(&self) -> &UIView {
        &self.view
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => self.attached.view.set_continuous(!paused),
            HostProp::FrameRate(rate) => self.attached.view.set_frame_rate(rate),
            HostProp::RenderScale(scale) => {
                self.view
                    .ivars()
                    .render_scale
                    .set(nsh_render_component::control::render_scale(scale));
                resize(&self.view);
            }
            HostProp::Unknown => {}
        }
        self.update(RenderUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        // The protocol's own commands are the host's: a reset/recover
        // reaches the view's control channel, a capture waits for the next
        // presented frame.
        match name {
            commands::RESET => {
                self.attached.view.reset();
                return;
            }
            commands::RECOVER => {
                self.attached.view.recover();
                return;
            }
            commands::CAPTURE => {
                match CaptureCommand::parse(args) {
                    Ok(command) => {
                        self.presenter.request_capture(command);
                        // A clean or paused viewport would never present the
                        // frame the request waits for. Asking the source for
                        // a frame marks it dirty (a control signal, never a
                        // blocking wait), so the capture answers on the next
                        // presented frame however idle the viewport was.
                        self.attached.view.request_frame();
                    }
                    Err(error) => self.presenter.report(RenderEvent::Error(error)),
                }
                return;
            }
            _ => {}
        }
        self.update(RenderUpdate::Command {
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

impl IosHost {
    /// Forwards a business update to the view's update channel, when the
    /// source took one: a `None` attachment receives the control channel only.
    fn update(&self, update: RenderUpdate) {
        if let Some(updates) = &self.attached.updates {
            updates(update);
        }
    }
}
