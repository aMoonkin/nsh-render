//! The bridge contract between a renderer and a Native Shell window.
//!
//! nsh-render is a bridge: an application that already owns a renderer
//! (Vulkan, Metal, a custom engine) hands the library frames, and the
//! library puts them on screen. This crate is the contract the two sides
//! meet at. The native view, composition, the zero-copy transport and its
//! fence, DPI, visibility, back pressure, input, statistics and lifecycle
//! are the library's side of it; the renderer's side is one trait,
//! [`Renderer`]. The crate deliberately depends on `serde_json` alone:
//! no rendering API, no window system, no NSH engine.
//!
//! The library also ships a renderer of its own — the starter scene
//! vocabulary in `nsh-render-scene`, drawn by the wgpu or software backend
//! through the hosting contract in `nsh-render-runtime`. That renderer is
//! the reference consumer of this contract: it reaches the hosts through
//! `RuntimeSource` like any other source, and nothing it can do is closed to
//! an external engine.
//!
//! Each role lives in its own module: `update` (ordered updates and their
//! queue), `input` (native input), `frame` (CPU frames and the presenter
//! gate), `presenter` (the frames a platform presenter receives, their
//! delivery channel, the Linux DMA-BUF contract and the Windows
//! shared-texture handshake), `source`
//! (the renderer interface the platform hosts are written against), `event`
//! (the channel every attached view reports through), `presentation` (how
//! frames reach the screen and what their texels mean), `stats` (what a
//! worker reports), `error` (the error type) and [`protocol`] (the wire
//! names, error codes and payload constructors). The crate root re-exports
//! every public item, so callers keep using `nsh_render_core::…` paths.

mod error;
mod event;
mod frame;
mod input;
mod presentation;
mod presenter;
pub mod protocol;
mod source;
mod stats;
mod targets;
mod update;

/// The JSON value props, commands and business events carry. Re-exported so
/// the crates and applications built on this contract name the channel's
/// value type without taking their own serde_json dependency.
pub use serde_json::Value as JsonValue;

pub use error::RenderError;
pub use event::{EventSink, RenderEvent};
pub use frame::{FrameGate, PhysicalSize, RenderFrame};
pub use input::{
    ButtonMask, GesturePhase, Key, KeyPhase, Modifiers, PointerButton, PointerDevice, PointerId,
    PointerInput, PointerPhase, RenderInput, TextPhase,
};
pub use presentation::{AlphaMode, ColorSpace, FrameFormat, PresentMode};
#[cfg(target_vendor = "apple")]
pub use presenter::SharedSurface;
pub use presenter::{
    AdapterLuid, Frame, FrameDelivery, FrameLease, FrameOutlet, FrameSink, MAX_TARGET_SLOTS,
    MIN_TARGET_SLOTS, TARGET_SLOTS,
};
#[cfg(target_os = "linux")]
pub use presenter::{DmaBufFrame, DmaBufPlane};
#[cfg(target_os = "windows")]
pub use presenter::{SharedFrame, SharedHandles, TexturePool};
pub use source::{
    AttachedView, FrameClock, FrameKinds, Renderer, SourceCapabilities, SourceView, ViewBinding,
};
pub use stats::RenderStats;
#[cfg(target_os = "linux")]
pub use targets::TargetDmaBufPlane;
pub use targets::{
    AcquiredTarget, TargetCompletion, TargetDescription, TargetHandle, TargetHint, TargetLease,
    TargetSync, Targets,
};
pub use update::{DEFAULT_UPDATE_CAPACITY, RenderUpdate, UpdateQueue, UpdateSink};

pub use protocol::{error_json, stats_json};
