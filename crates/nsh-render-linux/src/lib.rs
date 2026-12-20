//! GTK 4 native-component registration and the Linux presenter for
//! nsh-render.
//!
//! Frames reach the screen through the GTK 4 render pipeline: a
//! `Frame::Readback` (`nsh_render_core::Frame::Readback`) is wrapped in a
//! `GdkMemoryTexture` and drawn by the view's widget, so the portable path
//! works on X11, Wayland and software renderers alike. A GPU source's
//! readback is reported as `PresentMode::Readback`; a CPU source's pixels,
//! through `cpu::frame`, as `PresentMode::Upload`.
//!
//! The crate compiles empty off Linux, like the other platform crates.

#![cfg(target_os = "linux")]

use std::rc::Rc;
use std::sync::Arc;

pub use nsh_platform_linux::Components;
use nsh_render_core::Renderer;

mod capabilities;
mod capture;
pub mod cpu;
mod host;
mod input;
mod mailbox;
mod presenter;
mod targets;
#[cfg(test)]
mod test_support;
mod widget;

/// Registers a renderer as an NSH native component: every mounted view
/// attaches to the source through the [`Renderer`] contract and shows
/// the frames it produces.
pub fn register<S: Renderer>(components: &Components, name: &'static str, source: S) {
    let source = Arc::new(source);
    components.register(
        name,
        Rc::new(move |context| Box::new(host::LinuxHost::new(context, source.clone()))),
    );
}
