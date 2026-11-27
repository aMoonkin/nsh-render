//! One dependency for applications that embed a Native Shell render view.
//!
//! The bridge contract is re-exported at the crate root and the enabled
//! backend, component and platform crates under modules. An application
//! depends on this facade alone: this is the only crate that knows which
//! backend belongs to which platform.
//!
//! The platform crates compile as empty crates on other targets, so they
//! are unconditional dependencies and platforms need no features. The
//! built-in renderer is a mode: `renderer` (on by default) enables the
//! backend, today `wgpu`, which pulls in the hosting contract, the starter
//! scene vocabulary and the raw wgpu re-export. Built with no default
//! features, the facade is the bridge contract alone: the graph contains
//! no runtime, scene or backend crate, and `register_source` (where the
//! platform has a native presenter) is the only registration entry point.

pub use nsh_render_core::*;

pub use nsh_render_core as core;

#[cfg(feature = "wgpu")]
pub use nsh_render_scene as scene;

/// The starter scene vocabulary, minus its draw list: the root [`Frame`] is
/// the presenter's frame and the draw list is [`scene::Frame`].
#[cfg(feature = "wgpu")]
pub use nsh_render_scene::{
    Draw, DrawId, Light, Lines, Material, Mesh, Pick, PickResult, Scene, Shading, View,
};

/// The hosting contract a clock-driven backend implements.
#[cfg(feature = "wgpu")]
pub use nsh_render_runtime::{
    AdapterPreference, MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult, RenderOptions, Runtime,
    RuntimeSource, ViewHandle,
};

#[cfg(all(feature = "wgpu", not(target_arch = "wasm32")))]
pub use nsh_render_wgpu as backend;

/// The raw wgpu crate the backend is built against.
///
/// Scene code takes its GPU types from here, so it cannot pull a second,
/// incompatible wgpu version into the build.
#[cfg(feature = "wgpu")]
pub use wgpu;

#[cfg(feature = "component")]
pub use nsh_render_component as component;

#[cfg(target_os = "macos")]
pub use nsh_render_macos as native;
#[cfg(target_os = "windows")]
pub use nsh_render_windows as native;

#[cfg(target_arch = "wasm32")]
pub use nsh_render_web as web;

/// Registers `name` as an NSH native component that draws a neutral scene.
///
/// The name an application writes. `make_scene` returns the application's
/// [`nsh_render_scene::Scene`] — the backend-neutral draw vocabulary —
/// and the facade wraps it in the wgpu backend's `NeutralScene`, so the
/// application states what to draw and never names a rendering API. A scene
/// that also produces business events implements
/// [`nsh_render_wgpu::SceneEvents`] next to `Scene`; the adapter drains that
/// queue and forwards the events through the host.
///
/// The backend behind it is the one the facade enabled, so a second backend
/// changes this function rather than the call sites. The application states
/// what it wants from the device as backend-neutral [`RenderOptions`]; the
/// facade builds the backend's device domain from them, so no application
/// code names one. [`register_wgpu`] stays the backend-specific escape hatch
/// for a custom `WgpuScene` or options `RenderOptions` cannot express, and
/// [`register_source`] is the bring-your-own-renderer entry point below the
/// scene layer.
///
/// On a target without a native presenter (WebAssembly) this entry point
/// does not exist.
#[cfg(all(feature = "wgpu", any(target_os = "macos", target_os = "windows")))]
pub fn register_component<S, F>(
    components: &native::Components,
    name: &'static str,
    options: RenderOptions,
    make_scene: F,
) where
    S: nsh_render_scene::Scene + nsh_render_wgpu::SceneEvents + Send,
    F: Fn() -> S + Send + Sync + 'static,
{
    let domain =
        nsh_render_wgpu::WgpuDeviceDomain::new(nsh_render_wgpu::WgpuOptions::from(options));
    let capabilities = domain.frame_capabilities();
    native::register(
        components,
        name,
        RuntimeSource::new(
            nsh_render_wgpu::WgpuRuntime::<nsh_render_wgpu::NeutralScene<S>>::neutral(domain),
            capabilities,
            move || nsh_render_wgpu::NeutralScene::new(make_scene()),
        ),
    );
}

/// Registers `name` on the wgpu backend.
///
/// The backend-specific entry point: a wgpu scene plus the device domain its
/// views share. Use it when the application needs options beyond
/// [`RenderOptions`] (the backend's limits, its target preference or its
/// frame-rate fallback); [`register_component`] is the application-facing
/// name and builds the domain from backend-neutral options.
#[cfg(all(feature = "wgpu", any(target_os = "macos", target_os = "windows")))]
pub fn register_wgpu<S, F>(
    components: &native::Components,
    name: &'static str,
    domain: nsh_render_wgpu::WgpuDeviceDomain,
    make_scene: F,
) where
    S: nsh_render_wgpu::WgpuScene,
    F: Fn() -> S + Send + Sync + 'static,
{
    let capabilities = domain.frame_capabilities();
    native::register(
        components,
        name,
        RuntimeSource::new(
            nsh_render_wgpu::WgpuRuntime::<S>::new(domain),
            capabilities,
            make_scene,
        ),
    );
}

/// Registers `name` as an NSH native component over a bare frame source.
///
/// The bring-your-own-renderer entry point: `source` implements
/// [`FrameSource`] — it declares its [`SourceCapabilities`] and clock mode,
/// attaches one view per mount and presents frames through the view's
/// [`FrameOutlet`]. The scene vocabulary never appears at this interface.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn register_source<S: FrameSource>(
    components: &native::Components,
    name: &'static str,
    source: S,
) {
    native::register(components, name, source);
}

/// The contract and the enabled backend's public items, for one glob
/// import.
pub mod prelude {
    pub use nsh_render_core::*;

    #[cfg(feature = "wgpu")]
    pub use nsh_render_runtime::{
        AdapterPreference, MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult, RenderOptions,
        Runtime, RuntimeSource, ViewHandle,
    };

    /// The starter scene vocabulary, minus its draw list: the root `Frame`
    /// is the presenter's frame and the draw list is
    /// `nsh_render::scene::Frame`.
    #[cfg(feature = "wgpu")]
    pub use nsh_render_scene::{
        Draw, DrawId, Light, Lines, Material, Mesh, Pick, PickResult, Scene, Shading, View,
    };

    #[cfg(all(feature = "wgpu", not(target_arch = "wasm32")))]
    pub use nsh_render_wgpu::*;
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;

    #[cfg(feature = "wgpu")]
    #[test]
    fn the_prelude_covers_the_contract_and_the_raw_wgpu_crate() {
        let _mode: PresentMode = PresentMode::SharedTexture;
        let extent = crate::wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        };
        assert_eq!(extent.width, 1);
    }

    #[test]
    fn the_prelude_covers_the_bridge_contract_without_a_renderer() {
        let _clock: FrameClock = FrameClock::Pushing;
        let _capacity: usize = DEFAULT_UPDATE_CAPACITY;
    }
}
