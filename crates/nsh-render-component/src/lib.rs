//! The NSH native-component host rules shared by the platform hosts.
//!
//! The macOS and Windows presenters interpret the same component protocol:
//! the `paused` and `frameRate` props, the capture environment variables,
//! the `error`/`frameStats` event forwarding, the frame gate and the JS
//! pointer command. This crate owns those rules once, as pure Rust over
//! `nsh-render-core` types, so a host only supplies the platform side (a
//! window, a presenter, a clock) and the same logic can be tested on any
//! machine. It deliberately has no vendor, backend or platform dependency.
//!
//! Empty off native targets (WebAssembly), like NSH's other platform crates.

#![cfg(not(target_arch = "wasm32"))]

pub mod capture;
pub mod control;
pub mod events;
pub mod frame;
pub mod pending;
pub mod pointer;

pub use capture::CaptureRequest;
pub use control::HostProp;
pub use events::forward_event;
pub use frame::gated_frame_sink;
pub use pending::{PreSpawnMessage, PreSpawnQueue};
pub use pointer::PointerAdapter;
