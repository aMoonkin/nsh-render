//! Shared Apple presentation core for nsh-render: IOSurface allocation, the
//! host-owned target pool, the coalescing mailbox, CPU upload and PNG
//! capture.
//!
//! macOS (`nsh-render-macos`) and iOS (`nsh-render-ios`) show frames through
//! the same Core Animation model: a retained, sRGB-tagged IOSurface assigned
//! to a layer's `contents`. Everything that is independent of AppKit or
//! UIKit lives here, so both presenters share one implementation of the
//! IOSurface layout rules, the stage-2 target pool and its slot bookkeeping,
//! the worker-to-main-queue mailbox, the framework's CPU upload and the
//! zero-copy surface capture.
//!
//! The crate compiles empty on targets other than Apple's, like the other
//! platform crates.

#![cfg(target_vendor = "apple")]

pub mod capture;
pub mod cpu;
mod iosurface;
pub mod mailbox;
pub mod targets;

pub use iosurface::RetainedSurface;
