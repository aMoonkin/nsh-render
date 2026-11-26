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
