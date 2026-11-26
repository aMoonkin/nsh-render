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
//! Registration is lazy: the source's view — and with it the device — is
//! attached by the first `draw`, the first moment the host adapter's LUID
//! can be read from the window's device context. The component brings its
//! own frame clock, because NSH's Windows host has no display link a
//! component could arm; a pushing source owns its loop instead.

#![cfg(target_os = "windows")]

use std::rc::Rc;
use std::sync::Arc;

pub use nsh_platform_windows::Components;
use nsh_render_core::FrameSource;

mod capture;
mod clock;
mod composed;
mod host;
mod presenter;

/// Registers a frame source as an NSH native component: every mounted view
/// attaches to the source through the [`FrameSource`] contract and shows
/// the frames it produces.
pub fn register<S: FrameSource>(components: &Components, name: &'static str, source: S) {
    let source = Arc::new(source);
    components.register(
        name,
        Rc::new(move |context| Box::new(host::WindowsHost::new(context, source.clone()))),
    );
}
