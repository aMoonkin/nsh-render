//! One dependency for applications that embed a Native Shell render view.
//!
//! The backend-neutral contract is re-exported at the crate root and the
//! enabled backend, component and platform crates under modules. An
//! application depends on this facade alone: this is the only crate that
//! knows which backend belongs to which platform.
//!
//! The platform crates compile as empty crates on other targets, so they
//! are unconditional dependencies and platforms need no features. The wgpu
//! backend and the component host rules are feature-gated because they are
//! only meaningful on their own targets.

pub use nsh_render_core::*;

pub use nsh_render_core as core;

#[cfg(all(feature = "wgpu", not(target_arch = "wasm32")))]
pub use nsh_render_wgpu as backend;

/// The raw wgpu crate the backend is built against.
///
/// Scene code takes its GPU types from here, so it cannot pull a second,
/// incompatible wgpu version into the build.
pub use wgpu;

#[cfg(feature = "component")]
pub use nsh_render_component as component;

#[cfg(target_os = "macos")]
pub use nsh_render_macos as native;
#[cfg(target_os = "windows")]
pub use nsh_render_windows as native;

#[cfg(target_arch = "wasm32")]
pub use nsh_render_web as web;

/// Registers `name` as an NSH native component whose views render `scene`.
///
/// The name an application writes. The backend behind it is the one the
/// facade enabled, so a second backend changes this function rather than the
/// call sites. The application states what it wants from the device as
/// backend-neutral [`RenderOptions`]; the facade builds the backend's device
/// domain from them, so no application code names one. [`register_wgpu`]
/// stays the backend-specific escape hatch for options `RenderOptions`
/// cannot express.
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
    S: nsh_render_wgpu::WgpuScene,
    F: Fn() -> S + 'static,
{
    let domain =
        nsh_render_wgpu::WgpuDeviceDomain::new(nsh_render_wgpu::WgpuOptions::from(options));
    register_wgpu(components, name, domain, make_scene);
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
    F: Fn() -> S + 'static,
{
    native::register(
        components,
        name,
        nsh_render_wgpu::WgpuRuntime::<S>::new(domain),
        make_scene,
    );
}

/// The contract and the enabled backend's public items, for one glob
/// import.
pub mod prelude {
    pub use nsh_render_core::*;

    #[cfg(all(feature = "wgpu", not(target_arch = "wasm32")))]
    pub use nsh_render_wgpu::*;
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;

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
}
