//! Native registration for the TSX DCC example. Layout and controls live in
//! `App.tsx`; this crate owns the neutral scene.

// The scene and its protocol are reachable only through the presenter
// entries (macOS, Windows, Linux, iOS, wasm) or the scene's unit tests. A target
// with no presenter has neither use, so compiling them there would leave
// every item dead; gate the modules to exactly those.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_arch = "wasm32",
    test
))]
mod protocol;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_arch = "wasm32",
    test
))]
mod scene;

use nsh_core::prelude::*;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_arch = "wasm32"
))]
use nsh_render::RenderOptions;

/// The crate's UI set, which `App.tsx` imports as `dcc-demo/native`. On the
/// native platforms it registers nothing of its own; on the web it publishes
/// the viewport's source, which `renderComponent` mounts through the
/// `RenderHost` class. The same neutral scene draws on every target.
#[native_module("dcc-demo/native")]
fn native(registry: &mut Registry) {
    __nsh_render_components_web(registry);
}

// One registration body for macOS, Windows, Linux, iOS and the web: the macro
// stamps the per-platform entries the generated hosts call, so this crate
// names no `nsh-platform-*` crate. Both viewport elements share this
// domain's Device/Queue, and the facade wraps the neutral scene in the wgpu
// backend's `NeutralScene`. On Windows the scene is presented as Direct2D
// bitmaps; the backend's Windows policy pins the device to D3D12, which
// is what the composition presenter can share textures with.
//
// The same body registers the scene on every presenter target: on macOS,
// Windows, Linux and iOS behind the platform hosts, and on wasm through the
// web runtime (`register_scene` wraps the neutral scene in `PlainWebScene`),
// which draws into the page's `<canvas>` when its host registered one.
//
// Requesting 4x MSAA exercises the negotiation path in a real app: the
// native backends and the web canvas all render into a multisampled
// attachment, so the request is honoured on every presenter target. A
// device that cannot supply four samples reports the downgrade once as
// `targetChanged` (shown in STATUS).
nsh_render::components!(
    fn register(components: &nsh_render::Components) {
        let mut options = RenderOptions::default();
        options.sample_count = 4;
        nsh_render::register_scene(components, protocol::COMPONENT, options, || {
            scene::Scene::new(scene::Picking::Runtime)
        });
    }
);
