//! The NSH native-component host: source, presenter and window wiring.

use std::sync::{Arc, atomic::Ordering};

use dispatch2::DispatchQueue;
use nsh_platform_macos::{
    ComponentContext, NativeComponent,
    objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, msg_send,
        rc::{Retained, Weak},
    },
    objc2_app_kit::NSView,
};
use nsh_render_component::{CaptureRequest, HostProp, forward_event, gated_frame_sink};
use nsh_render_core::{
    AttachedView, FrameDelivery, FrameOutlet, RenderUpdate, Renderer, ViewBinding,
};
use objc2_core_foundation::CGRect;
use objc2_quartz_core::kCAGravityResize;
use serde_json::Value as JsonValue;

use crate::clock;
use crate::presenter::MainThreadPresenter;
use crate::view::{NativeRenderView, NativeRenderViewIvars, extent};

pub(crate) struct MacHost {
    view: Retained<NativeRenderView>,
    attached: AttachedView,
    presenter: MainThreadPresenter,
}

impl MacHost {
    pub(crate) fn new<S: Renderer>(context: ComponentContext, source: Arc<S>) -> Self {
        let mtm = MainThreadMarker::new().expect("native components mount on the main thread");
        // SAFETY: NSView's designated initializer.
        let view: Retained<NativeRenderView> = unsafe {
            msg_send![super(NativeRenderView::alloc(mtm).set_ivars(NativeRenderViewIvars::default())), initWithFrame: CGRect::ZERO]
        };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            // SAFETY: an immutable Core Animation constant.
            layer.setContentsGravity(unsafe { kCAGravityResize });
        }

        let event_sink = forward_event({
            let context = context.clone();
            move |name, data| context.emit(name, data)
        });
        let presenter = MainThreadPresenter::new(&view, event_sink.clone());
        let frame_sink = gated_frame_sink(presenter.alive.clone(), {
            let presenter = presenter.clone();
            move |delivery: FrameDelivery| {
                // A driven source renders inside the display link's tick, on
                // the main thread already: hopping through the main queue
                // from there aborts the process (`dispatch_sync` onto a
                // queue the caller owns). Present in place instead.
                if presenter.on_main_thread() {
                    presenter.clone().present(delivery);
                    return;
                }
                let presenter = presenter.clone();
                DispatchQueue::main().exec_sync(move || presenter.present(delivery));
            }
        });
        let (size, scale) = extent(&view);
        let attached = source.attach(ViewBinding {
            // The outlet's credits are the depth of the pool the backend
            // builds, so a pushing source's backpressure matches it.
            outlet: FrameOutlet::with_credits(frame_sink, source.outlet_credits()),
            events: event_sink,
            size,
            scale,
        });
        view.ivars().view.replace(Some(attached.view.clone()));
        view.ivars().updates.replace(attached.updates.clone());
        view.ivars()
            .self_weak
            .replace(Some(Weak::from_retained(&view)));
        // The view's display link drives a driven source's clock while the
        // viewport shows; dropped before the source's view is shut down.
        view.ivars().clock.replace(Some(Box::new(clock::Clock::new(
            &view,
            source,
            attached.view.clone(),
        ))));
        view.ivars().capture.replace(CaptureRequest::from_env());
        Self {
            view,
            attached,
            presenter,
        }
    }
}

impl Drop for MacHost {
    fn drop(&mut self) {
        self.presenter.alive.store(false, Ordering::Release);
        // The clock goes first: no link fires and no notification reaches
        // the view after this.
        self.view.ivars().clock.replace(None);
        // The window-key observers go next: no late focus or cancel can
        // reach the source after its view's shutdown.
        self.view.observe_window_key_status(None);
        self.attached.view.shutdown();
    }
}

impl NativeComponent for MacHost {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => self.attached.view.set_continuous(!paused),
            HostProp::FrameRate(rate) => self.attached.view.set_frame_rate(rate),
            HostProp::Unknown => {}
        }
        self.update(RenderUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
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

impl MacHost {
    /// Forwards a business update to the view's update channel, when the
    /// source took one: a `None` attachment receives the control channel only.
    fn update(&self, update: RenderUpdate) {
        if let Some(updates) = &self.attached.updates {
            updates(update);
        }
    }
}
