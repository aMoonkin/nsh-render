//! AppKit native-component registration and the macOS presenter for
//! nsh-render.
//!
//! A Metal device renders into retained, sRGB-tagged IOSurfaces that the
//! layer shows as its contents: that path copies no pixels through the CPU.
//! A CPU source's pixels reach the same surface through
//! `cpu::surface`, the framework's one upload. An IOSurface that cannot be
//! allocated is an explicit error; a native presenter has no CPU readback
//! fallback.

#![cfg(target_os = "macos")]

use std::rc::Rc;
use std::sync::Arc;

pub use nsh_platform_macos::Components;
use nsh_render_core::Renderer;

// The IOSurface presentation core is shared with the iOS presenter
// (`nsh-render-apple`); these aliases keep the platform modules addressing
// it through `crate::…` as before.
pub use nsh_render_apple::cpu;
pub(crate) use nsh_render_apple::{mailbox, targets};

mod capture;
mod clock;
mod host;
mod input;
mod presenter;
mod view;

/// The macOS name for the shared Apple target pool.
pub(crate) use crate::targets::AppleTargetPool as MacTargetPool;

/// Registers a renderer as an NSH native component: every mounted view
/// attaches to the source through the [`Renderer`] contract and shows
/// the frames it produces.
pub fn register<S: Renderer>(components: &Components, name: &'static str, source: S) {
    let source = Arc::new(source);
    components.register(
        name,
        Rc::new(move |context| Box::new(host::MacHost::new(context, source.clone()))),
    );
}
