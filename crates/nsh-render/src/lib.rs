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
pub use nsh_render_wgpu as wgpu;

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
