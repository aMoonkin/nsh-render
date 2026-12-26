//! One dependency for applications that embed a Native Shell render view.
//!
//! The bridge contract is re-exported at the crate root and the enabled
//! backend, component and platform crates under modules. An application
//! depends on this facade alone: this is the only crate that knows which
//! backend belongs to which platform.
//!
//! The platform crates compile as empty crates on other targets, so they
//! are unconditional dependencies and platforms need no features. The
//! built-in renderer is a mode: `renderer` (on by default) enables the
//! backend, today `wgpu`, which pulls in the hosting contract, the starter
//! scene vocabulary and the raw wgpu re-export. Built with no default
//! features, the facade is the bridge contract alone: the graph contains
//! no runtime, scene or backend crate, and `register_renderer` (where the
//! platform has a presenter) is the only registration entry point.
//!
//! Registration itself is one [`components!`] invocation at the
//! application crate's root: it writes the native platforms' entries —
//! macOS, Windows, Linux and iOS — and the web entry the crate's
//! `#[native_module]` calls from a single body, so the crate keeps no
//! per-platform registration functions and depends on no `nsh-platform-*`
//! crate.

pub use nsh_render_core::*;

pub use nsh_render_core as core;

#[cfg(feature = "wgpu")]
pub use nsh_render_scene as scene;

/// The starter scene vocabulary, minus its draw list: the root [`Frame`] is
/// the presenter's frame and the draw list is [`scene::Frame`].
#[cfg(feature = "wgpu")]
pub use nsh_render_scene::{
    Draw, DrawId, Light, Lines, Material, Mesh, Pick, PickChannels, PickId, PickKind, PickQuery,
    PickRect, PickResult, Scene, SelectionCoordinator, SelectionToken, Shading, View,
};

/// The hosting contract a clock-driven backend implements.
#[cfg(feature = "wgpu")]
pub use nsh_render_runtime::{
    AdapterPreference, MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult, RenderOptions, Runtime,
    RuntimeSource, ViewHandle,
};

#[cfg(all(feature = "wgpu", not(target_arch = "wasm32")))]
pub use nsh_render_wgpu as backend;

/// The raw wgpu crate the backend is built against.
///
/// Scene code takes its GPU types from here, so it cannot pull a second,
/// incompatible wgpu version into the build.
#[cfg(feature = "wgpu")]
pub use wgpu;

#[cfg(feature = "component")]
pub use nsh_render_component as component;

#[cfg(target_os = "ios")]
pub use nsh_render_ios as native;
#[cfg(target_os = "linux")]
pub use nsh_render_linux as native;
#[cfg(target_os = "macos")]
pub use nsh_render_macos as native;
#[cfg(target_os = "windows")]
pub use nsh_render_windows as native;

/// The framework's one copy for a CPU source on macOS.
///
/// A source that renders on the CPU hands tightly packed RGBA8 pixels to
/// `cpu::surface` and presents the returned frame. The framework writes the
/// pixels into an IOSurface once; [`nsh_render_core::PresentMode::Upload`]
/// and `readbackBytes` report that copy.
#[cfg(target_os = "macos")]
pub mod cpu {
    pub use nsh_render_macos::cpu::*;
}
/// The framework's one copy for a CPU source on iOS.
///
/// A source that renders on the CPU hands tightly packed RGBA8 pixels to
/// `cpu::surface` and presents the returned frame. The framework writes the
/// pixels into an IOSurface once; [`nsh_render_core::PresentMode::Upload`]
/// and `readbackBytes` report that copy.
#[cfg(target_os = "ios")]
pub mod cpu {
    pub use nsh_render_ios::cpu::*;
}
/// The framework's one copy for a CPU source on Linux.
///
/// A source that renders on the CPU hands tightly packed RGBA8 pixels to
/// `cpu::frame` and presents the returned frame. The framework writes the
/// pixels into a CPU buffer once; [`nsh_render_core::PresentMode::Upload`]
/// and `readbackBytes` report that copy.
#[cfg(target_os = "linux")]
pub mod cpu {
    pub use nsh_render_linux::cpu::*;
}
/// The framework's one copy for a CPU source on Windows.
///
/// A source that renders on the CPU hands tightly packed RGBA8 pixels to
/// `cpu::shared` and presents the returned frame. The framework writes the
/// pixels into a shared texture once; [`nsh_render_core::PresentMode::Upload`]
/// and `readbackBytes` report that copy.
#[cfg(target_os = "windows")]
pub mod cpu {
    pub use nsh_render_windows::cpu::*;
}

#[cfg(target_arch = "wasm32")]
pub use nsh_render_web as web;

/// The iOS component registry: what a [`components!`] body fills.
#[cfg(target_os = "ios")]
pub use nsh_render_ios::Components;
/// The Linux component registry: what a [`components!`] body fills.
#[cfg(target_os = "linux")]
pub use nsh_render_linux::Components;
/// The macOS component registry: what a [`components!`] body fills.
#[cfg(target_os = "macos")]
pub use nsh_render_macos::Components;
/// The web component registry: the source table behind the `RenderHost`
/// class the app's `#[native_module]` exports.
#[cfg(target_arch = "wasm32")]
pub use nsh_render_web::Components;
/// The Windows component registry: what a [`components!`] body fills.
#[cfg(target_os = "windows")]
pub use nsh_render_windows::Components;

/// Registers the application's render components with one body on every
/// platform that has a presenter: macOS, Windows, Linux, iOS and the web.
///
/// ```rust,ignore
/// nsh_render::components!(fn register(components: &nsh_render::Components) {
///     nsh_render::register_renderer(components, "app.viewport", MyEngine);
/// });
/// ```
///
/// The body is the whole registration. The macro stamps the per-platform
/// entries NSH's generated native hosts call on every view —
/// `#[native_components(macos)]`, `#[native_components(windows)]`,
/// `#[native_components(linux)]` and `#[native_components(ios)]`, one on
/// `nsh_render::native::Components`
/// each — and one
/// `__nsh_render_components_web` entry the crate's `#[native_module]`
/// calls with its `Registry`; that entry fills
/// `nsh_render::web::Components`, installs the host class and publishes
/// the sources, and does nothing off WebAssembly. Invoke it once, at the
/// crate's root (`lib.rs`), as `#[native_components]` itself requires:
/// the hosts find the entries there, and the attribute's own compile
/// check says so when they are not.
///
/// The body compiles on every presenter target, so a native-only
/// registration entry (`register_scene`, `register_wgpu_scene`) sits under
/// `#[cfg(not(target_arch = "wasm32"))]`.
///
/// Nothing has to be imported for the macro itself: the entries carry
/// NSH's attribute by its qualified path (`nsh_core::element`), so an
/// application that does not import NSH's prelude still compiles. The
/// crate needs its `nsh-core` dependency regardless (for
/// `#[native_module]`), and the body calls whichever registration entry
/// point it needs — `register_renderer`, `register_scene` or
/// `register_wgpu_scene` — through `nsh_render`. They are code spans rather
/// than links because the entries do not exist on every target the
/// documentation builds for.
#[macro_export]
macro_rules! components {
    (fn $name:ident($arg:ident : & nsh_render::Components) $body:block) => {
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "windows",
            target_arch = "wasm32"
        ))]
        fn $name($arg: &$crate::Components) {
            let _ = $arg;
            $body
        }

        #[nsh_core::element::native_components(linux)]
        fn __nsh_render_components_linux(c: &$crate::native::Components) {
            $name(c)
        }

        #[nsh_core::element::native_components(macos)]
        fn __nsh_render_components_macos(c: &$crate::native::Components) {
            $name(c)
        }

        #[nsh_core::element::native_components(ios)]
        fn __nsh_render_components_ios(c: &$crate::native::Components) {
            $name(c)
        }

        #[nsh_core::element::native_components(windows)]
        fn __nsh_render_components_windows(c: &$crate::native::Components) {
            $name(c)
        }

        /// The crate's `#[native_module]` calls this with its `Registry`;
        /// off WebAssembly it does nothing.
        #[doc(hidden)]
        fn __nsh_render_components_web(registry: &mut nsh_core::element::Registry) {
            let _ = registry;
            #[cfg(target_arch = "wasm32")]
            {
                let components = $crate::web::Components::new();
                $name(&components);
                components.finish(registry);
            }
        }
    };
}

/// Registers `name` as an NSH native component that draws a neutral scene.
///
/// The name an application writes. `make_scene` returns the application's
/// [`nsh_render_scene::Scene`] — the backend-neutral draw vocabulary —
/// and the facade wraps it in the wgpu backend's `NeutralScene`, so the
/// application states what to draw and never names a rendering API. A scene
/// that also produces business events overrides
/// [`nsh_render_scene::Scene::take_events`]; the adapter drains that queue
/// and forwards the events through the host.
///
/// The backend behind it is the one the facade enabled, so a second backend
/// changes this function rather than the call sites. The application states
/// what it wants from the device as backend-neutral [`RenderOptions`]; the
/// facade builds the backend's device domain from them, so no application
/// code names one. [`register_wgpu_scene`] stays the backend-specific escape hatch
/// for a custom `WgpuScene` or options `RenderOptions` cannot express, and
/// [`register_renderer`] is the bring-your-own-renderer entry point below the
/// scene layer.
///
/// The same entry exists on the web (under `feature = "wgpu"`), where it
/// registers the scene with the web host's `nsh_render_web::Components`
/// table: the scene is wrapped in `nsh_render_web::PlainWebScene` and
/// driven by a `nsh_render_web::WebSceneRuntime::lazy`, which requests the
/// browser's WebGPU device on the first attach and recovers it after a loss.
/// An application therefore registers one scene on macOS, Windows, Linux,
/// iOS and the web without an `#[cfg]`.
#[cfg(all(
    feature = "wgpu",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "windows"
    )
))]
pub fn register_scene<S, F>(
    components: &native::Components,
    name: &'static str,
    options: RenderOptions,
    make_scene: F,
) where
    S: nsh_render_scene::Scene + Send,
    F: Fn() -> S + Send + Sync + 'static,
{
    let domain =
        nsh_render_wgpu::WgpuDeviceDomain::new(nsh_render_wgpu::WgpuOptions::from(options));
    let capabilities = domain.frame_capabilities();
    native::register(
        components,
        name,
        RuntimeSource::new(
            nsh_render_wgpu::WgpuRuntime::<nsh_render_wgpu::NeutralScene<S>>::neutral(domain),
            capabilities,
            move || nsh_render_wgpu::NeutralScene::new(make_scene()),
        ),
    );
}

/// Registers `name` as a web component that draws a neutral scene.
///
/// The web's `register_scene`: the scene is wrapped in
/// `nsh_render_web::PlainWebScene` — the web has no scene clock, so its
/// `advance` does nothing — and driven by a
/// `nsh_render_web::WebSceneRuntime::lazy` behind the same `RuntimeSource`
/// the native platforms use. The device is requested on the first attach and
/// recovered, with the native backend's bounded policy, after `device.lost`.
/// The app's `components!` body names this entry on every presenter target.
#[cfg(all(feature = "wgpu", target_arch = "wasm32"))]
pub fn register_scene<S, F>(
    components: &web::Components,
    name: &'static str,
    options: RenderOptions,
    make_scene: F,
) where
    S: nsh_render_scene::Scene + Send,
    F: Fn() -> S + Send + Sync + 'static,
{
    // The web runtime presents into a host-owned `<canvas>` when the page
    // registers one, with the stage 1 readback as its fallback. The alpha
    // mode carries through so a premultiplied viewport is handled correctly.
    let capabilities = SourceCapabilities::webgpu_canvas().with_alpha(options.alpha);
    let runtime = nsh_render_web::WebSceneRuntime::<nsh_render_web::PlainWebScene<S>>::lazy(
        nsh_render_web::WebOptions::default(),
    );
    let source = RuntimeSource::new(runtime, capabilities, move || {
        nsh_render_web::PlainWebScene::new(make_scene())
    });
    components.register_renderer(name, source);
}

/// Registers `name` on the wgpu backend.
///
/// The backend-specific entry point: a wgpu scene plus the device domain its
/// views share. Use it when the application needs options beyond
/// [`RenderOptions`] (the backend's limits, its target preference or its
/// frame-rate fallback); [`register_scene`] is the application-facing
/// name and builds the domain from backend-neutral options.
#[cfg(all(
    feature = "wgpu",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "windows"
    )
))]
pub fn register_wgpu_scene<S, F>(
    components: &native::Components,
    name: &'static str,
    domain: nsh_render_wgpu::WgpuDeviceDomain,
    make_scene: F,
) where
    S: nsh_render_wgpu::WgpuScene,
    F: Fn() -> S + Send + Sync + 'static,
{
    let capabilities = domain.frame_capabilities();
    native::register(
        components,
        name,
        RuntimeSource::new(
            nsh_render_wgpu::WgpuRuntime::<S>::new(domain),
            capabilities,
            make_scene,
        ),
    );
}

/// Registers `name` as an NSH native component over a bare renderer.
///
/// The bring-your-own-renderer entry point: `source` implements
/// [`Renderer`] — it declares its [`SourceCapabilities`] and clock mode,
/// attaches one view per mount and presents frames through the view's
/// [`FrameOutlet`]. The scene vocabulary never appears at this interface.
///
/// On the native platforms the registration lands in the platform's
/// component registry; on the web it lands in the UI set's `Components`,
/// which the `RenderHost` class mounts.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "windows"
))]
pub fn register_renderer<S: Renderer>(
    components: &native::Components,
    name: &'static str,
    source: S,
) {
    native::register(components, name, source);
}

/// Registers `name` over a bare renderer on the web.
///
/// [`register_renderer`] for the web runtime: the source table the app's
/// `#[native_module]` publishes to TSX, where `renderComponent` mounts it
/// through the `RenderHost` class.
#[cfg(target_arch = "wasm32")]
pub fn register_renderer<S: Renderer>(components: &web::Components, name: &'static str, source: S) {
    components.register_renderer(name, source);
}

/// The contract and the enabled backend's public items, for one glob
/// import.
pub mod prelude {
    pub use nsh_render_core::*;

    #[cfg(feature = "wgpu")]
    pub use nsh_render_runtime::{
        AdapterPreference, MAX_READBACK_BYTES, ReadbackRequest, ReadbackResult, RenderOptions,
        Runtime, RuntimeSource, ViewHandle,
    };

    /// The starter scene vocabulary, minus its draw list: the root `Frame`
    /// is the presenter's frame and the draw list is
    /// `nsh_render::scene::Frame`.
    #[cfg(feature = "wgpu")]
    pub use nsh_render_scene::{
        Draw, DrawId, Light, Lines, Material, Mesh, Pick, PickChannels, PickId, PickKind,
        PickQuery, PickRect, PickResult, Scene, SelectionCoordinator, SelectionToken, Shading,
        View,
    };

    #[cfg(all(feature = "wgpu", not(target_arch = "wasm32")))]
    pub use nsh_render_wgpu::*;
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;

    #[cfg(feature = "wgpu")]
    #[test]
    fn the_prelude_covers_the_contract_and_the_raw_wgpu_crate() {
        let _mode: PresentMode = PresentMode::SharedTexture;
        let extent = crate::wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        };
        assert_eq!(extent.width, 1);
    }

    #[test]
    fn the_prelude_covers_the_bridge_contract_without_a_renderer() {
        let _clock: FrameClock = FrameClock::Pushing;
        let _capacity: usize = DEFAULT_UPDATE_CAPACITY;
    }

    /// The same `register_scene` body compiles on the web: the facade wraps
    /// the application scene in `PlainWebScene` over a lazy web runtime. The
    /// test is a compile-time proof (it is checked with `--target
    /// wasm32-unknown-unknown --tests`), since the browser test runner is
    /// not part of the local matrix.
    #[cfg(all(target_arch = "wasm32", feature = "wgpu"))]
    #[test]
    fn register_scene_expands_on_the_web() {
        use nsh_render_scene::{Frame, Scene, View};

        struct Demo;

        impl Scene for Demo {
            fn frame(
                &mut self,
                _view: &View,
                _frame: &mut Frame,
            ) -> Result<(), nsh_render_core::RenderError> {
                Ok(())
            }
        }

        let components = crate::web::Components::new();
        crate::register_scene(
            &components,
            "demo.viewport",
            crate::RenderOptions::default(),
            || Demo,
        );
    }
}
