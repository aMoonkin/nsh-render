//! The web host for NSH's WebAssembly runtime: the host side of the
//! renderer interface, and the built-in renderer behind the hosting
//! contract.
//!
//! `WebPresenter` is the web's counterpart of the macOS and Windows
//! hosts, written against `nsh-render-core` alone: it attaches one
//! `Renderer` per view, arms the driven clock on `requestAnimationFrame`
//! while the view is visible and non-empty, presents `Frame::Readback`
//! frames as PNG bytes on the component's surface, forwards visibility,
//! size, scale, the frame-rate cap and shutdown to the source's
//! `SourceView`, and reports statistics and events through the same
//! `EventSink` the native hosts use. It knows no renderer.
//!
//! The built-in renderer is the `renderer` feature (on by default):
//! `WebSceneRuntime` owns a WebGPU device domain, draws the
//! backend-neutral scene vocabulary with the same
//! `nsh_render_scene_wgpu::SceneRenderer` the native backend uses and reads
//! each frame back offscreen. It satisfies the hosting contract like
//! macOS's and Windows' wgpu runtimes and reaches the presenter through
//! `RuntimeSource`, exactly as they do — so an application can bring its
//! own `Renderer` on web, and deleting the renderer feature leaves a
//! working host.
//!
//! `Components` and `RenderHost` are the registration seam: an
//! application's one `components!` body fills a `Components` through
//! `register_renderer`, `finish` installs the host class in the crate's
//! `#[native_module]` UI set, and TSX's `renderComponent` mounts one
//! `RenderHost` per view. Every frame crosses the same `WebPresenter` the
//! built-in renderer's scene path uses.
//!
//! The runtime, the presenter and the component registry exist only on
//! WebAssembly, like NSH's other platform crates off their targets. The
//! shared [`WebOptions`] compiles everywhere, so construction options and
//! their validation are tested on the host.

#[cfg(target_arch = "wasm32")]
mod components;
mod options;
#[cfg(target_arch = "wasm32")]
mod presenter;
#[cfg(all(target_arch = "wasm32", feature = "renderer"))]
mod runtime;

#[cfg(target_arch = "wasm32")]
pub use components::{Components, HostFrame, RenderHost};
pub use options::WebOptions;
#[cfg(target_arch = "wasm32")]
pub use presenter::{PresentedFrame, WebPresenter, WebSurface, png_bytes};
#[cfg(all(target_arch = "wasm32", feature = "renderer"))]
pub use runtime::{TARGET_FORMAT, WebHandle, WebScene, WebSceneRuntime};
