//! The NSH native-component host: worker, presenter and window wiring.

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
use nsh_render_core::{FrameDelivery, FrameOutlet, Runtime, SceneUpdate, ViewHandle};
use objc2_core_foundation::CGRect;
use objc2_quartz_core::kCAGravityResize;
use serde_json::Value as JsonValue;

use crate::clock;
use crate::presenter::MainThreadPresenter;
use crate::view::{NativeRenderView, NativeRenderViewIvars, resize};

pub(crate) struct MacHost<R: Runtime> {
    view: Retained<NativeRenderView>,
    handle: R::Handle,
    presenter: MainThreadPresenter,
}

impl<R: Runtime> MacHost<R> {
    pub(crate) fn new(
        context: ComponentContext,
        runtime: R,
        make_scene: &dyn Fn() -> R::Scene,
    ) -> Self {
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

        let presenter = MainThreadPresenter::new(&view);
        let frame_sink = gated_frame_sink(presenter.alive.clone(), {
            let presenter = presenter.clone();
            move |delivery: FrameDelivery| {
                let presenter = presenter.clone();
                DispatchQueue::main().exec_sync(move || presenter.present(delivery));
            }
        });
        let event_sink = forward_event({
            let context = context.clone();
            move |name, data| context.emit(name, data)
        });
        let handle = runtime.spawn(make_scene(), FrameOutlet::new(frame_sink), event_sink);
        let erased: Arc<dyn crate::view::ErasedViewHandle> = Arc::new(handle.clone());
        view.ivars().handle.replace(Some(erased));
        view.ivars()
            .self_weak
            .replace(Some(Weak::from_retained(&view)));
        // The view's display link drives the runtime's clock while the
        // viewport shows; dropped before the worker shuts down.
        view.ivars().clock.replace(Some(Box::new(clock::Clock::new(
            &view,
            runtime,
            handle.clone(),
        ))));
        view.ivars().capture.replace(CaptureRequest::from_env());
        resize(&view);
        Self {
            view,
            handle,
            presenter,
        }
    }
}

impl<R: Runtime> Drop for MacHost<R> {
    fn drop(&mut self) {
        self.presenter.alive.store(false, Ordering::Release);
        // The clock goes first: no link fires and no notification reaches
        // the view after this.
        self.view.ivars().clock.replace(None);
        // The window-key observers go next: no late focus or cancel can
        // reach the worker after its shutdown.
        self.view.observe_window_key_status(None);
        self.handle.shutdown();
    }
}

impl<R: Runtime> NativeComponent for MacHost<R> {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => self.handle.set_continuous(!paused),
            HostProp::FrameRate(rate) => self.handle.set_frame_rate(rate),
            HostProp::Unknown => {}
        }
        self.handle.update(SceneUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        self.handle.update(SceneUpdate::Command {
            name: name.into(),
            args: args.clone(),
        });
    }

    fn set_animated_number(&mut self, name: &str, value: f64) {
        self.handle.update(SceneUpdate::AnimatedNumber {
            name: name.into(),
            value,
        });
    }

    fn set_animated_color(&mut self, name: &str, value: u32) {
        self.handle.update(SceneUpdate::AnimatedColor {
            name: name.into(),
            value,
        });
    }
}
