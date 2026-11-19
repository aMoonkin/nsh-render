//! Native registration for the TSX DCC example. Layout and controls live in
//! `App.tsx`; this crate owns only scenes and rendering resources.

#[allow(non_snake_case)]
mod DccScene;

use nsh_core::prelude::*;
use nsh_render_wgpu::{WgpuDeviceDomain, WgpuOptions};

/// The crate's UI set, which `App.tsx` imports as `dcc-demo/native`. The
/// example's only view is a native component, so the set registers nothing:
/// the viewport is declared with `nativeComponent("dcc.viewport")` below.
#[native_module("dcc-demo/native")]
fn native(_registry: &mut Registry) {}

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
