//! The scene's runtime hosts: `NativeHost` on the native wgpu render worker
//! and `WebHost` in the web runtime. Both drive the shared `Scene`.

#[cfg(not(target_arch = "wasm32"))]
mod native;
mod web;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::NativeHost;
pub(crate) use web::WebHost;
