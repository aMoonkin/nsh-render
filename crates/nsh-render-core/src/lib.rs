//! Backend-neutral contracts for application-controlled native render views.
//!
//! The crate deliberately knows nothing about wgpu, a window system or NSH's
//! engine. Rendering backends and platform presenters build on these types.
//!
//! Each role lives in its own module: `update` (business updates and their
//! queue), `input` (native input), `frame` (CPU frames and the presenter
//! gate), `presenter` (the frames a platform presenter receives, their
//! delivery channel and the Windows shared-texture handshake), `source`
//! (the frame-source seam the platform hosts are written against), `host`
//! (the scene-driven runtime above it), `options` (backend-neutral device
//! options), `scene` (the backend-neutral draw vocabulary), `presentation`
//! (how frames reach the screen and what their texels mean), `stats` (what
//! a worker reports), `readback` (texel readback requests), `error` (the
//! error type) and [`protocol`] (the wire names, error codes and payload
//! constructors). The crate root re-exports every public item, so callers
//! keep using `nsh_render_core::…` paths; the one exception is the draw
//! list, re-exported as [`DrawFrame`] so it does not shadow the presenter's
//! [`Frame`].

mod error;
mod frame;
mod host;
mod input;
mod options;
mod presentation;
mod presenter;
pub mod protocol;
mod readback;
pub mod scene;
mod source;
mod stats;
mod update;

pub use error::RenderError;
pub use frame::{FrameGate, PhysicalSize, RenderFrame};
pub use host::{DEFAULT_UPDATE_CAPACITY, EventSink, RenderEvent, Runtime, UpdateSink, ViewHandle};
pub use input::{
    ButtonMask, GesturePhase, Key, KeyPhase, Modifiers, PointerButton, PointerDevice, PointerId,
    PointerInput, PointerPhase, RenderInput,
};
pub use options::{AdapterPreference, RenderOptions};
pub use presentation::{AlphaMode, ColorSpace, FrameFormat, PresentMode};
#[cfg(target_vendor = "apple")]
pub use presenter::SharedSurface;
pub use presenter::{
    AdapterLuid, Frame, FrameDelivery, FrameLease, FrameOutlet, FrameSink, TARGET_SLOTS,
};
#[cfg(target_os = "windows")]
pub use presenter::{SharedFrame, SharedHandles, TexturePool};
pub use readback::{MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult};
pub use scene::Frame as DrawFrame;
pub use scene::{
    Draw, DrawId, Light, Lines, Material, Mesh, Pick, PickResult, Scene, Shading, View,
};
pub use source::{
    AttachedView, FrameClock, FrameKinds, FrameSource, RuntimeSource, SourceCapabilities,
    SourceView, ViewBinding,
};
pub use stats::RenderStats;
pub use update::{RenderUpdate, UpdateQueue};

pub use protocol::{error_json, stats_json};
