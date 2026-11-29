//! A deterministic software backend for the backend-neutral scene vocabulary.
//!
//! [`CpuRuntime`] implements the host interface (`nsh_render_runtime::Runtime`
//! and `ViewHandle`) with one worker thread per view. The worker rasterises the
//! scene's draw list — clear color, depth-tested meshes with flat or
//! lambert shading, and line segments after them — into premultiplied RGBA8
//! and delivers a `nsh_render_core::Frame::Readback`, the contract's
//! test/benchmark representation this crate enables with `readback-frames`.
//! The result is deterministic: the same scene at the same size produces the
//! same pixels.
//!
//! # Capabilities
//!
//! The software backend grants a sample count of **1** only: it has no
//! multisampling, so a larger [`nsh_render_runtime::RenderOptions::sample_count`]
//! is downgraded. The contract has no backend-neutral capability negotiation
//! yet (that path lives in the wgpu backend), so the grant is reported
//! through [`CpuRuntime::granted_sample_count`] and documented here rather
//! than through a `targetChanged` event.

mod raster;
mod runtime;

pub use runtime::{CpuHandle, CpuRuntime};
