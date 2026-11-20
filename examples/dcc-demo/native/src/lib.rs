//! Native registration for the TSX DCC example. Layout and controls live in
//! `App.tsx`; this crate owns only scenes and rendering resources.

#[cfg(not(target_arch = "wasm32"))]
#[allow(non_snake_case)]
mod DccScene;
mod scene;
mod web;

use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_render_wgpu::{WgpuDeviceDomain, WgpuOptions};

/// The crate's UI set, which `App.tsx` imports as `dcc-demo/native`. On
/// macOS it registers nothing to render: the viewport is declared with
/// `nativeComponent("dcc.viewport")` below. On the web there are no native
/// components, so the set exports the `WebViewport` class, which renders
/// the same scene through WebGPU and `<Canvas>`.
#[native_module("dcc-demo/native")]
fn native(registry: &mut Registry) {
    registry.class::<web::WebViewport>();
}

/// Registers the viewport on every generated macOS AppView. Both viewport
/// elements share this domain's Device/Queue and typed GPU resource cache.
#[native_components(macos)]
fn components(components: &nsh_platform_macos::Components) {
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    nsh_render_macos::register_wgpu(
        components,
        "dcc.viewport",
        domain,
        DccScene::DccScene::default,
    );
}
