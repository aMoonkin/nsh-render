//! The hosting contract between the `nsh-render` facade and a clock-driven,
//! worker-per-view backend.
//!
//! `nsh-render-core`'s frame-source interface is the display half of the
//! contract: anything that can produce frames for a view. This crate is the
//! layer above it — a [`Runtime`] is a renderer of its own: it owns a
//! device domain, spawns one worker per view and consumes the ordered
//! updates and input a bare frame source never sees. A platform host drives
//! a `FrameSource`, never a `Runtime` directly; [`RuntimeSource`] adapts
//! any `Runtime` and its content factory into one.
//!
//! A runtime spawns one [`ViewHandle`] per view, ticks the runtime's shared
//! clock and hands every frame to the application-provided sinks. The
//! content type is opaque here — the platform never calls into it.
//!
//! The crate also owns the hosted-renderer family's options
//! ([`RenderOptions`], [`AdapterPreference`]) and a hosted renderer's
//! texel-readback service ([`ReadbackRequest`], [`ReadbackResult`]). It
//! depends on `nsh-render-core` alone.

mod options;
mod readback;
mod runtime;
mod source;

pub use options::{AdapterPreference, RenderOptions};
pub use readback::{MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult};
pub use runtime::{Runtime, ViewHandle};
pub use source::RuntimeSource;
