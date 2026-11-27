//! Native registration for the TSX DCC example. Layout and controls live in
//! `App.tsx`; this crate owns the neutral scene and the web host.

mod hosts;
mod protocol;
mod scene;

use nsh_core::prelude::*;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use nsh_render::RenderOptions;

/// The crate's UI set, which `App.tsx` imports as `dcc-demo/native`. On
/// native platforms it registers nothing to render: the viewport is
/// declared with `nativeComponent("dcc.viewport")` below. On the web there
/// are no native components, so the set exports the `WebHost` class, which
/// renders the same neutral scene through WebGPU and `<Canvas>`.
#[native_module("dcc-demo/native")]
fn native(registry: &mut Registry) {
    registry.class::<hosts::WebHost>();
}

/// Registers the viewport on every generated macOS AppView. Both viewport
/// elements share this domain's Device/Queue, and the facade wraps the
/// neutral scene in the wgpu backend's `NeutralScene`.
#[native_components(macos)]
fn components(components: &nsh_platform_macos::Components) {
    // Requesting 4x MSAA exercises the negotiation path in a real app: MSAA
    // is not implemented yet, so the domain grants 1x and each viewport
    // reports the downgrade once as `targetChanged` (shown in STATUS).
    let mut options = RenderOptions::default();
    options.sample_count = 4;
    nsh_render::register_component(components, protocol::COMPONENT, options, || {
        scene::Scene::new(scene::Picking::Runtime)
    });
}

/// Registers the viewport on every generated Windows AppView: the same
/// scene and the same options as the macOS registration, presented as
/// Direct2D bitmaps. The backend's Windows policy pins the device to D3D12,
/// which is what the composition presenter can share textures with.
#[cfg(target_os = "windows")]
#[native_components(windows)]
fn components(components: &nsh_platform_windows::Components) {
    // The same 4x MSAA request as on macOS: granted as 1x and reported
    // once per viewport as `targetChanged`.
    let mut options = RenderOptions::default();
    options.sample_count = 4;
    nsh_render::register_component(components, protocol::COMPONENT, options, || {
        scene::Scene::new(scene::Picking::Runtime)
    });
}
