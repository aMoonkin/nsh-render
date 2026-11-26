//! Win32/Direct2D native-component registration and the Windows presenter
//! for nsh-render.
//!
//! Frames take one of two paths: a shared D3D12 texture the host's D3D11
//! device draws directly (no CPU copy), or an asynchronous CPU readback
//! whose RGBA8 pixels become a cached `ID2D1Bitmap1`. The presenter opens
//! the shared pool on the first shared frame and falls back to readback if
//! it cannot; a capture run asks for readback because a shared frame has no
//! pixels to dump. The viewport itself is a DirectComposition visual with
//! its own swap chain, so moving, resizing or fading it does not repaint
//! the window.
//!
//! Registration is lazy: the worker — and with it the domain's device — is
//! spawned by the first `draw`, the first moment the host adapter's LUID
//! can be read from the window's device context. The component brings its
//! own frame clock, because NSH's Windows host has no display link a
//! component could arm.

#![cfg(target_os = "windows")]

use std::rc::Rc;

pub use nsh_platform_windows::Components;
use nsh_render_core::Runtime;

mod capture;
mod clock;
mod composed;
mod host;
mod presenter;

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
        Rc::new(move |context| {
            Box::new(host::WindowsHost::new(
                context,
                runtime.clone(),
                &make_scene,
            ))
        }),
    );
}
