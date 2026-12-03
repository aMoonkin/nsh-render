//! The NSH native-component host rules shared by the platform hosts.
//!
//! The macOS and Windows presenters interpret the same component protocol:
//! the `paused` and `frameRate` props, the capture environment variables,
//! the `error`/`frameStats` event forwarding, the frame gate and the JS
//! pointer command. This crate owns those rules once, as pure Rust over
//! `nsh-render-core` types, so a host only supplies the platform side (a
//! window, a presenter, a clock) and the same logic can be tested on any
//! machine. It deliberately has no vendor, backend or platform dependency,
//! and it compiles on WebAssembly so the web host reads the same props, the
//! same frame gate and the same pointer state machine as the native hosts.
//!
//! The capture environment variables are the one native-only rule: a
//! browser has no `NSH_RENDER_CAPTURE` file to write.

#[cfg(not(target_arch = "wasm32"))]
pub mod capture;
pub mod control;
pub mod events;
pub mod frame;
pub mod keymap;
pub mod pending;
pub mod pointer;

#[cfg(not(target_arch = "wasm32"))]
pub use capture::CaptureRequest;
pub use control::HostProp;
pub use events::forward_event;
pub use frame::gated_frame_sink;
pub use pending::{PreSpawnMessage, PreSpawnQueue};
pub use pointer::PointerAdapter;
