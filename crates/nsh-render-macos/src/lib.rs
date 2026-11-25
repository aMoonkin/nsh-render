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
use nsh_render_wgpu::{WgpuDeviceDomain, WgpuScene};

mod capture;
mod clock;
mod host;
mod input;
mod presenter;
mod view;

/// Registers a wgpu scene as an NSH native component.
pub fn register_wgpu<S, F>(
    components: &Components,
    name: &'static str,
    domain: WgpuDeviceDomain,
    make_scene: F,
) where
    S: WgpuScene,
    F: Fn() -> S + 'static,
{
    components.register(
        name,
        Rc::new(move |context| Box::new(host::MacHost::new(context, domain.clone(), &make_scene))),
    );
}
