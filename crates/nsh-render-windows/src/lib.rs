//! Win32/Direct2D native-component registration and the Windows presenter
//! for nsh-render.
//!
//! Frames reach the screen through a shared D3D12 texture the host's D3D11
//! device draws directly (no CPU copy); a CPU source's pixels reach the same
//! texture through `cpu::shared`, the framework's one upload. A shared
//! texture the host cannot open is an explicit error — a native presenter has
//! no CPU readback fallback. The viewport itself is a DirectComposition
//! visual with its own swap chain, so moving, resizing or fading it does not
//! repaint the window.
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
use nsh_render_core::Renderer;

mod capture;
mod clock;
mod composed;
pub mod cpu;
mod host;
mod presenter;
mod targets;

pub use host::DISPLAY_SCALE_PROP;
pub use presenter::stages::{
    PresentStageStats, StageTiming, present_stage_note, present_stage_stats,
};

/// Registers a renderer as an NSH native component: every mounted view
/// attaches to the source through the [`Renderer`] contract and shows
/// the frames it produces.
pub fn register<S: Renderer>(components: &Components, name: &'static str, source: S) {
    let source = Arc::new(source);
    components.register(
        name,
        Rc::new(move |context| Box::new(host::WindowsHost::new(context, source.clone()))),
    );
}
