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

// One registration body for both native platforms: the macro stamps the
// per-platform entries the generated hosts call, so this crate names no
// `nsh-platform-*` crate. Both viewport elements share this domain's
// Device/Queue, and the facade wraps the neutral scene in the wgpu
// backend's `NeutralScene`. On Windows the scene is presented as Direct2D
// bitmaps; the backend's Windows policy pins the device to D3D12, which
// is what the composition presenter can share textures with.
//
// Requesting 4x MSAA exercises the negotiation path in a real app: MSAA
// is not implemented yet, so the domain grants 1x and each viewport
// reports the downgrade once as `targetChanged` (shown in STATUS).
nsh_render::components!(
    fn register(components: &nsh_render::native::Components) {
        let mut options = RenderOptions::default();
        options.sample_count = 4;
        nsh_render::register_component(components, protocol::COMPONENT, options, || {
            scene::Scene::new(scene::Picking::Runtime)
        });
    }
);
