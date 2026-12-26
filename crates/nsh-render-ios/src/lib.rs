//! UIKit native-component registration and the iOS presenter for nsh-render.
//!
//! Frames reach the screen through Core Animation: a Metal device renders
//! into retained, sRGB-tagged IOSurfaces that the view's backing layer shows
//! as its `contents`, copying no pixels through the CPU. A CPU source's
//! pixels reach the same surface through `cpu::surface`, the framework's one
//! upload. An IOSurface that cannot be allocated is an explicit error; a
//! native presenter has no CPU readback fallback.
//!
//! The presenter shares the Apple IOSurface core (`nsh-render-apple`) with
//! macOS: the host-owned target pool, the coalescing mailbox and the capture
//! path are the same implementation. The iOS-specific half is the UIKit
//! view, the `CADisplayLink` clock with application-lifecycle pauses, the
//! touch/Apple Pencil/gesture input mapping and hardware keyboard presses.
//!
//! The crate compiles empty off iOS; the pure UIKit input mapping and the
//! touch pointer table are compiled for its unit tests on every host, so
//! `cargo test -p nsh-render-ios` exercises them on macOS and Linux without
//! a simulator.

// The contract edge is unconditional so the dependency-direction guard sees
// it on every target; the crate's host-compiled test module uses it too.
use nsh_render_core as _;

#[cfg(any(target_os = "ios", test))]
mod input;

#[cfg(target_os = "ios")]
mod capture;
#[cfg(target_os = "ios")]
mod clock;
#[cfg(target_os = "ios")]
mod host;
#[cfg(target_os = "ios")]
mod presenter;
#[cfg(target_os = "ios")]
mod view;

#[cfg(target_os = "ios")]
pub use host::IosHost;
#[cfg(target_os = "ios")]
pub use nsh_platform_ios::{ComponentContext, ComponentFactory, Components, NativeComponent};
#[cfg(target_os = "ios")]
pub use nsh_render_apple::cpu;

/// The renderer contract under the presenter's local name: a source that
/// implements `nsh_render_core::Renderer` is accepted by [`register`] and
/// [`make`].
#[cfg(target_os = "ios")]
pub use nsh_render_core::Renderer as FrameSource;

#[cfg(target_os = "ios")]
use std::{rc::Rc, sync::Arc};

/// Registers a renderer as an NSH native component: every mounted view
/// attaches to the source through the [`FrameSource`] contract and shows
/// the frames it produces.
#[cfg(target_os = "ios")]
pub fn register<S: FrameSource>(components: &Components, name: &str, source: S) {
    let source = Arc::new(source);
    components.register(
        name,
        Rc::new(move |context| Box::new(host::IosHost::new(context, source.clone()))),
    );
}

/// Makes one component for `context` over `source`, without registering it.
///
/// Useful to a host that builds components directly rather than through a
/// [`Components`] registry.
#[cfg(target_os = "ios")]
pub fn make<S: FrameSource>(source: S, context: ComponentContext) -> Box<dyn NativeComponent> {
    Box::new(host::IosHost::new(context, Arc::new(source)))
}
