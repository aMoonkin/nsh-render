//! AppKit native-component registration and the macOS presenter for
//! nsh-render.
//!
//! A Metal device renders into retained, sRGB-tagged IOSurfaces that the
//! layer shows as its contents: that path copies no pixels through the CPU.
//! A surface that cannot be allocated falls back to the portable RGBA
//! readback path, which makes one `sRGB` `CGImage` per frame.

#![cfg(target_os = "macos")]

use std::rc::Rc;
use std::sync::Arc;

pub use nsh_platform_macos::Components;
use nsh_render_core::FrameSource;

mod capture;
mod clock;
mod host;
mod input;
mod presenter;
mod view;

/// Registers a frame source as an NSH native component: every mounted view
/// attaches to the source through the [`FrameSource`] contract and shows
/// the frames it produces.
pub fn register<S: FrameSource>(components: &Components, name: &'static str, source: S) {
    let source = Arc::new(source);
    components.register(
        name,
        Rc::new(move |context| Box::new(host::MacHost::new(context, source.clone()))),
    );
}
