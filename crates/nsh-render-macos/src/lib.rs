//! AppKit native-component registration and the macOS presenter for
//! nsh-render.
//!
//! A Metal device renders into retained, sRGB-tagged IOSurfaces that the
//! layer shows as its contents: that path copies no pixels through the CPU.
//! A surface that cannot be allocated falls back to the portable RGBA
//! readback path, which makes one `sRGB` `CGImage` per frame.

#![cfg(target_os = "macos")]

use std::rc::Rc;

pub use nsh_platform_macos::Components;
use nsh_render_core::Runtime;

mod capture;
mod clock;
mod host;
mod input;
mod presenter;
mod view;

/// Registers a runtime as an NSH native component: `make_scene` produces the
/// application scene for every mounted view.
pub fn register<R: Runtime>(
    components: &Components,
    name: &'static str,
    runtime: R,
    make_scene: impl Fn() -> R::Scene + 'static,
) {
    components.register(
        name,
        Rc::new(move |context| Box::new(host::MacHost::new(context, runtime.clone(), &make_scene))),
    );
}
