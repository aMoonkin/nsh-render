//! The scene's web host. The native path no longer needs a host module: the
//! facade's `register_component` drives the neutral scene directly through
//! the wgpu backend.

mod web;

pub(crate) use web::WebHost;
