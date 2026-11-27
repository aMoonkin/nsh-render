//! The frame-source seam: anything that can produce frames for a view.
//!
//! `nsh-render` has two halves. The first is a renderer of its own — the
//! neutral [`crate::scene`] vocabulary, picking, and the backends that
//! rasterise it. The second is a way to display frames, and this module is
//! its public contract: a [`FrameSource`] produces [`crate::Frame`] values
//! for a view, and a platform host shows them. The scene vocabulary sits
//! above the seam and never leaks into it: a user who brings their own
//! renderer (Vulkan, Metal, a custom engine) implements this contract and
//! never meets a scene, a draw id or a backend type.
//!
//! # The two roles
//!
//! - **The source** implements [`FrameSource`]. It declares what it can
//!   deliver ([`SourceCapabilities`]) and who owns its clock
//!   ([`FrameClock`]), and it attaches one [`SourceView`] per view through
//!   [`FrameSource::attach`].
//! - **The host** owns the view, the presenter and — for a driven source —
//!   the clock. It asks for the capabilities before paying for a handoff,
//!   hands the source a [`FrameOutlet`] per view, reports visibility, size
//!   and scale through the [`SourceView`], and drives the shutdown.
//!
//! # The two clock owners
//!
//! A source is either *driven* or *pushing*:
//!
//! - **Driven** — the platform ticks it. The wgpu backend is this: the
//!   host arms a display link, calls [`FrameSource::tick`], and the source
//!   renders then. Its own target pool is the production brake the
//!   contract names, so it hands frames to [`FrameOutlet::present`].
//! - **Pushing** — the renderer owns its loop. The host tells it
//!   visible/hidden, size and scale and never ticks it; it presents when
//!   it has a frame. It must not outrun the presenter: it takes a lease
//!   with [`FrameOutlet::acquire`] *before* producing a frame and hands
//!   both to [`FrameOutlet::deliver`], so it is never more than
//!   [`crate::TARGET_SLOTS`] frames ahead of what the presenter released.
//!
//! A hidden or zero-sized view receives no work either way: the host
//! reports it through [`SourceView::set_visible`] and
//! [`SourceView::resize`], and a source produces nothing for it.
//!
//! # A minimal pushing source
//!
//! ```
//! use std::sync::Arc;
//!
//! use nsh_render_core::{
//!     AttachedView, Frame, FrameClock, FrameSource, PhysicalSize, RenderFrame,
//!     SourceCapabilities, SourceView, ViewBinding,
//! };
//!
//! /// A renderer the application already owns (a Vulkan engine, say).
//! struct Engine;
//!
//! impl FrameSource for Engine {
//!     fn capabilities(&self) -> SourceCapabilities {
//!         // CPU frames on every platform, the portable declaration.
//!         SourceCapabilities::default()
//!     }
//!
//!     fn clock(&self) -> FrameClock {
//!         FrameClock::Pushing
//!     }
//!
//!     fn id(&self) -> u64 {
//!         1
//!     }
//!
//!     fn attach(&self, view: ViewBinding) -> AttachedView {
//!         // Retarget the engine's own loop at this view; the loop then:
//!         //   1. waits until the view is visible and non-empty,
//!         //   2. takes a lease with `view.outlet.acquire()` — none, skip,
//!         //   3. renders into a CPU buffer it owns,
//!         //   4. hands both to `view.outlet.deliver(lease, frame)`.
//!         let _ = view;
//!         AttachedView {
//!             view: Arc::new(EngineView),
//!             // A bare frame source has no business-update channel.
//!             updates: None,
//!         }
//!     }
//! }
//!
//! struct EngineView;
//!
//! impl SourceView for EngineView {
//!     fn set_visible(&self, _visible: bool) {}
//!     fn set_continuous(&self, _continuous: bool) {}
//!     fn set_frame_rate(&self, _rate: Option<u32>) {}
//!     fn set_scale_factor(&self, _scale: f32) {}
//!     fn resize(&self, _size: PhysicalSize) {}
//!     fn shutdown(&self) {}
//! }
//! ```
//!
//! Deliberately not in this version: input and business updates for a bare
//! frame source (the scene-driven layer owns those), a `Frame` variant for
//! Linux external memory (declared in [`FrameKinds`] already, produced when
//! the Linux presenter lands), HDR/wide-gamut formats, and per-view
//! capability renegotiation after attach.

use std::sync::Arc;

use crate::{
    ColorSpace, DEFAULT_UPDATE_CAPACITY, EventSink, FrameFormat, PhysicalSize, PresentMode,
    RenderUpdate, Runtime, UpdateSink, ViewHandle,
};

#[cfg(target_os = "windows")]
use crate::AdapterLuid;

/// Who owns a source's frame clock.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameClock {
    /// The platform ticks the source: the host arms its display clock and
    /// the source renders when [`FrameSource::tick`] fires.
    #[default]
    Driven,
    /// The renderer owns its loop: the host reports visibility, size and
    /// scale and never ticks; the source presents when it has a frame,
    /// within the outlet's credits.
    Pushing,
}

/// The frame representations a source can produce, as a bit set.
///
/// Every set includes [`FrameKinds::READBACK`] — the CPU fallback is never
/// optional, and it stays visible in `RenderStats` (`presentMode`,
/// `readbackBytes`) when it is the path in use.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameKinds(u32);

impl FrameKinds {
    /// CPU pixels in a [`crate::RenderFrame`].
    pub const READBACK: Self = Self(1 << 0);
    /// An Apple IOSurface, valid for the present call.
    pub const IOSURFACE: Self = Self(1 << 1);
    /// A Windows shared D3D12 texture behind the pool handshake.
    pub const SHARED_TEXTURE: Self = Self(1 << 2);
    /// A Linux DMA-BUF. Declared for the contract's users; no `Frame`
    /// variant carries one until the Linux presenter lands.
    pub const DMA_BUF: Self = Self(1 << 3);

    /// The empty set.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Both sets' kinds.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether `kind` is in the set.
    pub const fn contains(self, kind: Self) -> bool {
        self.0 & kind.0 == kind.0
    }

    /// Whether the set is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The representation a host should prepare for first: a zero-copy
    /// kind when one is offered, else CPU readback.
    pub fn preferred(self) -> PresentMode {
        if self.contains(Self::IOSURFACE) {
            PresentMode::IoSurface
        } else if self.contains(Self::SHARED_TEXTURE) {
            PresentMode::SharedTexture
        } else if self.contains(Self::DMA_BUF) {
            PresentMode::DmaBuf
        } else {
            PresentMode::Readback
        }
    }
}

/// The frames a source can deliver for a view on this platform.
///
/// The host asks before paying for a handoff; the ground truth of what a
/// frame actually took stays in `RenderStats.present_mode` and, on Windows,
/// in the pool handshake — a capability is a promise of possibility, not a
/// claim about one delivered frame.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct SourceCapabilities {
    /// Every representation the source may deliver. Always includes
    /// [`FrameKinds::READBACK`]: [`SourceCapabilities::new`] adds it when a
    /// caller forgot, because the CPU fallback is never optional.
    pub kinds: FrameKinds,
    /// The representation the source prefers: the zero-copy one when the
    /// platform offers it.
    pub preferred: PresentMode,
    /// The texel format of the preferred representation; readback frames
    /// are always [`FrameFormat::Rgba8`].
    pub format: FrameFormat,
    /// The color space the frames are authored in.
    pub color_space: ColorSpace,
}

impl SourceCapabilities {
    /// Declares what a source can deliver; the CPU-readback kind is added
    /// to `kinds` unconditionally.
    pub fn new(
        kinds: FrameKinds,
        preferred: PresentMode,
        format: FrameFormat,
        color_space: ColorSpace,
    ) -> Self {
        Self {
            kinds: kinds.union(FrameKinds::READBACK),
            preferred,
            format,
            color_space,
        }
    }
}

impl Default for SourceCapabilities {
    /// The portable declaration: CPU readback frames, RGBA8, sRGB.
    fn default() -> Self {
        Self::new(
            FrameKinds::READBACK,
            PresentMode::Readback,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
        )
    }
}

/// One view's end of a frame source: the control channel the host drives.
///
/// The methods are state, not messages — a host writes them and the source
/// reads the same values, so no control change can be lost to a full
/// channel. They arrive on whichever thread the host calls from.
pub trait SourceView: Send + Sync + 'static {
    /// Reports whether the viewport is visible. While it is not, the view
    /// receives no work: no ticks for a driven source, and a pushing source
    /// must not produce for it.
    fn set_visible(&self, visible: bool);

    /// Enables or disables continuous production (`false`: on demand — a
    /// driven source renders a tick only when dirty, a pushing source
    /// presents only when its content changed).
    fn set_continuous(&self, continuous: bool);

    /// Sets the viewport's frame-rate cap in frames per second (`None`:
    /// the source-level fallback).
    fn set_frame_rate(&self, rate: Option<u32>);

    /// Sets the viewport's scale factor: how many physical texels one
    /// logical point covers.
    fn set_scale_factor(&self, scale: f32);

    /// Changes the physical target size. A zero-sized view receives no
    /// work.
    fn resize(&self, size: PhysicalSize);

    /// Detaches the view: the source stops producing for it, without
    /// joining its loop on the caller's thread.
    fn shutdown(&self);
}

/// What a host hands a source when one view attaches.
pub struct ViewBinding {
    /// Where the view's frames go, with the release ledger a pushing
    /// source draws its credits from.
    pub outlet: crate::FrameOutlet,
    /// Where errors and business events go.
    pub events: EventSink,
    /// The view's physical size at attach; [`SourceView::resize`] reports
    /// every change.
    pub size: PhysicalSize,
    /// The view's scale factor at attach; [`SourceView::set_scale_factor`]
    /// reports every change.
    pub scale: f32,
}

/// One attached view: its control channel, and for a scene-driven source
/// its business-update channel.
pub struct AttachedView {
    /// The view's control channel; the host drives it until shutdown.
    pub view: Arc<dyn SourceView>,
    /// The scene layer's update channel: props, commands and input for the
    /// view's scene. `None` for a bare frame source — a host drops business
    /// updates it cannot deliver.
    pub updates: Option<UpdateSink>,
}

/// Anything that can produce frames for a view.
///
/// This is the seam the platform hosts are written against: they know a
/// source by this contract and never by its renderer. A scene-driven
/// backend crosses it through [`RuntimeSource`]; a renderer of its own
/// implements it directly.
pub trait FrameSource: Send + Sync + 'static {
    /// What this source can deliver for a view on this platform.
    fn capabilities(&self) -> SourceCapabilities;

    /// Who owns this source's frame clock. The host arms its clock only
    /// for a driven source; a pushing source is never ticked.
    fn clock(&self) -> FrameClock;

    /// Attaches one view: the source starts producing frames for it.
    ///
    /// Called on the host's UI thread. The returned [`SourceView`] must be
    /// safe to drive from any thread; production itself belongs to the
    /// source's own threads or the tick.
    fn attach(&self, view: ViewBinding) -> AttachedView;

    /// A process-unique identifier useful for diagnostics and log lines.
    fn id(&self) -> u64;

    /// One display callback from the platform's clock, in seconds on the
    /// platform's monotonic clock, with this vsync's period in seconds.
    /// Only a driven source is ever ticked; the default does nothing.
    fn tick(&self, now: f64, interval: f64) {
        let _ = (now, interval);
    }

    /// The highest frame-rate cap among the source's visible viewports
    /// (`None`: one is uncapped, so the platform's clock runs at the
    /// display's rate). Meaningful only to a driven source's clock.
    fn max_frame_rate(&self) -> Option<u32> {
        None
    }

    /// Registers `listener` for changes to [`Self::max_frame_rate`];
    /// returns its id for [`Self::remove_frame_rate_listener`]. The
    /// platform's clock re-arms from it; the default never registers.
    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let _ = listener;
        0
    }

    /// Removes the frame-rate listener with `id`.
    fn remove_frame_rate_listener(&self, id: u64) {
        let _ = id;
    }

    /// The bound a host applies to messages it must queue before the view
    /// attaches (the Windows host's pre-spawn queue).
    fn update_capacity(&self) -> usize {
        DEFAULT_UPDATE_CAPACITY
    }

    /// Destroys the source's current device (a diagnostic a driven backend
    /// implements for its recovery runs): the next worker turn notices the
    /// loss and recovers. The default reports that there is no device.
    fn force_device_lost(&self) -> bool {
        false
    }

    /// Pins the source's device to the host window's adapter, so a shared
    /// texture can cross; returns the adapter the source will actually
    /// use. The default reports the pin unchanged (no device to move).
    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        luid
    }
}

/// A scene-driven [`Runtime`] paired with its scene factory, expressed as
/// a [`FrameSource`].
///
/// This is the bridge every scene-driven backend crosses, so the platform
/// hosts see exactly one seam: `attach` spawns the runtime's worker for the
/// view, the worker presents through the binding's outlet, and the
/// runtime's clock, caps and diagnostics answer the `FrameSource` queries.
/// A scene-driven runtime is always [`FrameClock::Driven`].
pub struct RuntimeSource<R: Runtime, F> {
    runtime: R,
    make_scene: F,
    capabilities: SourceCapabilities,
}

impl<R: Runtime, F> RuntimeSource<R, F> {
    /// Pairs `runtime` with the scene factory its views are spawned from
    /// and the capabilities the backend can deliver on this platform.
    pub fn new(runtime: R, capabilities: SourceCapabilities, make_scene: F) -> Self {
        Self {
            runtime,
            make_scene,
            capabilities,
        }
    }

    /// The adapted runtime.
    pub fn runtime(&self) -> &R {
        &self.runtime
    }
}

impl<R, F> FrameSource for RuntimeSource<R, F>
where
    R: Runtime,
    F: Fn() -> R::Scene + Send + Sync + 'static,
{
    fn capabilities(&self) -> SourceCapabilities {
        self.capabilities
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Driven
    }

    fn attach(&self, view: ViewBinding) -> AttachedView {
        let ViewBinding {
            outlet,
            events,
            size,
            scale,
        } = view;
        let handle = self.runtime.spawn((self.make_scene)(), outlet, events);
        handle.resize(size);
        handle.set_scale_factor(scale);
        let updates: UpdateSink = {
            let handle = handle.clone();
            Arc::new(move |update: RenderUpdate| handle.update(update))
        };
        AttachedView {
            view: Arc::new(RuntimeView(handle)),
            updates: Some(updates),
        }
    }

    fn id(&self) -> u64 {
        self.runtime.id()
    }

    fn tick(&self, now: f64, interval: f64) {
        self.runtime.tick(now, interval);
    }

    fn max_frame_rate(&self) -> Option<u32> {
        self.runtime.max_frame_rate()
    }

    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.runtime.add_frame_rate_listener(listener)
    }

    fn remove_frame_rate_listener(&self, id: u64) {
        self.runtime.remove_frame_rate_listener(id);
    }

    fn update_capacity(&self) -> usize {
        self.runtime.update_capacity()
    }

    fn force_device_lost(&self) -> bool {
        self.runtime.force_device_lost()
    }

    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        self.runtime.pin_adapter(luid)
    }
}

/// The [`SourceView`] over one runtime view's handle.
struct RuntimeView<H>(H);

impl<H: ViewHandle> SourceView for RuntimeView<H> {
    fn set_visible(&self, visible: bool) {
        self.0.set_visible(visible);
    }

    fn set_continuous(&self, continuous: bool) {
        self.0.set_continuous(continuous);
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        self.0.set_frame_rate(rate);
    }

    fn set_scale_factor(&self, scale: f32) {
        self.0.set_scale_factor(scale);
    }

    fn resize(&self, size: PhysicalSize) {
        self.0.resize(size);
    }

    fn shutdown(&self) {
        self.0.shutdown();
    }
}

#[cfg(test)]
mod tests;
