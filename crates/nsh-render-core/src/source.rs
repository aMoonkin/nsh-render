//! The renderer interface: anything that can produce frames for a view.
//!
//! `nsh-render` has two halves. The first is a way to display frames, and
//! this module is its public contract: a [`Renderer`] produces
//! [`crate::Frame`] values for a view, and a platform host shows them. The
//! second is a renderer of its own — the neutral scene vocabulary, picking,
//! and the backends that rasterise it. The scene vocabulary sits above the
//! interface and never leaks into it: a user who brings their own renderer
//! (Vulkan, Metal, a custom engine) implements this contract and never
//! meets a scene, a draw id or a backend type.
//!
//! # The two roles
//!
//! - **The source** implements [`Renderer`]. It declares what it can
//!   deliver ([`SourceCapabilities`]) and who owns its clock
//!   ([`FrameClock`]), and it attaches one [`SourceView`] per view through
//!   [`Renderer::attach`]. Those three are the required methods;
//!   everything else on the trait is a default — even [`Renderer::id`],
//!   the diagnostics label, which a bare source never writes by hand.
//! - **The host** owns the view, the presenter and — for a driven source —
//!   the clock. It asks for the capabilities before paying for a handoff,
//!   hands the source a [`FrameOutlet`] per view, reports visibility, size
//!   and scale through the [`SourceView`], forwards the view's ordered
//!   updates to the attached view's [`UpdateSink`] when one was returned,
//!   and drives the shutdown.
//!
//! # The two clock owners
//!
//! A source is either *driven* or *pushing*:
//!
//! - **Driven** — the platform ticks it. The wgpu backend is this: the
//!   host arms a display link, calls [`Renderer::tick`], and the source
//!   renders then. Its own target pool is the production brake the
//!   contract names, so it hands frames to [`FrameOutlet::present`].
//! - **Pushing** — the renderer owns its loop. The host tells it
//!   visible/hidden, size and scale and never ticks it; it presents when
//!   it has a frame. It must not outrun the presenter: it takes a lease
//!   with [`FrameOutlet::acquire`] *before* producing a frame and hands
//!   both to [`FrameOutlet::deliver`], so it is never more than the
//!   outlet's credits ([`crate::FrameOutlet::credits`], normally the
//!   depth of the source's target pool) frames ahead of what the
//!   presenter released.
//!
//! A hidden or zero-sized view receives no work either way: the host
//! reports it through [`SourceView::set_visible`] and
//! [`SourceView::resize`], and a source produces nothing for it.
//!
//! # The update channel
//!
//! [`AttachedView::updates`] is the bridge's ordered update channel, open
//! to every source: return a sink ([`AttachedView::with_updates`]) and the
//! host forwards the view's props, commands and input to it — the same
//! stream the built-in renderer's scenes receive; return none
//! ([`AttachedView::new`]) and the host drops them. A source that picks
//! its own content takes the input it needs from this channel. The
//! channel's coalescing and quota rules belong to the receiver;
//! [`crate::UpdateQueue`] is the reference implementation.
//!
//! # A minimal pushing source
//!
//! Six methods across two traits — three on [`Renderer`], three on
//! [`SourceView`] — and one registration: the loop refinements and the
//! diagnostics label are the traits' defaults.
//!
//! ```
//! use std::sync::Arc;
//!
//! use nsh_render_core::{
//!     AttachedView, Frame, FrameClock, Renderer, PhysicalSize, RenderFrame,
//!     SourceCapabilities, SourceView, ViewBinding,
//! };
//!
//! /// A renderer the application already owns (a Vulkan engine, say).
//! struct Engine;
//!
//! impl Renderer for Engine {
//!     fn capabilities(&self) -> SourceCapabilities {
//!         // CPU frames on every platform, the portable declaration.
//!         SourceCapabilities::default()
//!     }
//!
//!     fn clock(&self) -> FrameClock {
//!         FrameClock::Pushing
//!     }
//!
//!     fn attach(&self, view: ViewBinding) -> AttachedView {
//!         // Retarget the engine's own loop at this view; the loop then:
//!         //   1. waits until the view is visible and non-empty,
//!         //   2. takes a lease with `view.outlet.acquire()` — none, skip,
//!         //   3. renders into a CPU buffer it owns,
//!         //   4. hands both to `view.outlet.deliver(lease, frame)`.
//!         let _ = view;
//!         // `.with_updates(sink)` opens the view's ordered update channel
//!         // (props, commands and input); `new` has the host drop them.
//!         AttachedView::new(Arc::new(EngineView))
//!     }
//! }
//!
//! struct EngineView;
//!
//! impl SourceView for EngineView {
//!     fn set_visible(&self, _visible: bool) {}
//!     fn resize(&self, _size: PhysicalSize) {}
//!     fn shutdown(&self) {}
//! }
//! ```
//!
//! Deliberately not in this version: wide-gamut color spaces beyond extended
//! linear sRGB, and per-view capability renegotiation after attach. HDR
//! ([`FrameFormat::Rgba16Float`] with [`ColorSpace::Hdr`]) and
//! premultiplied alpha are expressible capabilities where a presenter
//! carries them.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use crate::{
    AlphaMode, ColorSpace, DEFAULT_UPDATE_CAPACITY, EventSink, FrameFormat, PhysicalSize,
    PresentMode, UpdateSink,
};

#[cfg(target_os = "windows")]
use crate::AdapterLuid;

/// Who owns a source's frame clock.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameClock {
    /// The platform ticks the source: the host arms its display clock and
    /// the source renders when [`Renderer::tick`] fires.
    #[default]
    Driven,
    /// The renderer owns its loop: the host reports visibility, size and
    /// scale and never ticks; the source presents when it has a frame,
    /// within the outlet's credits.
    Pushing,
}

/// The frame representations a source can produce, as a bit set.
///
/// A native GPU source declares its platform's zero-copy kind; a CPU source
/// declares [`FrameKinds::READBACK`], which is also what the web host takes.
/// A declaration is truthful: it never lists a kind the source cannot
/// produce. A web source declares [`FrameKinds::WEBGPU_CANVAS`] when the
/// host may own a `<canvas>` for it, keeping [`FrameKinds::READBACK`] for
/// the view attached without one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameKinds(u32);

impl FrameKinds {
    /// CPU pixels in a [`crate::RenderFrame`].
    pub const READBACK: Self = Self(1 << 0);
    /// An Apple IOSurface, valid for the present call.
    pub const IOSURFACE: Self = Self(1 << 1);
    /// A Windows shared D3D12 texture behind the pool handshake.
    pub const SHARED_TEXTURE: Self = Self(1 << 2);
    /// A Linux DMA-BUF carried by `Frame::DmaBuf`.
    pub const DMA_BUF: Self = Self(1 << 3);
    /// A browser `<canvas>` the host owns and the source draws into
    /// directly, with no frame crossing the WebAssembly boundary.
    pub const WEBGPU_CANVAS: Self = Self(1 << 4);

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
        if self.contains(Self::WEBGPU_CANVAS) {
            PresentMode::WebGpuCanvas
        } else if self.contains(Self::IOSURFACE) {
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
/// frame actually took stays in `RenderStats.present_mode` and
/// `RenderStats.readback_bytes`, so the declaration is a statement of
/// possibility, not a claim about one delivered frame.
///
/// The standard platforms have constructors — [`Self::readback`],
/// [`Self::iosurface`], [`Self::shared_texture`], [`Self::dma_buf`] and
/// [`Self::webgpu_canvas`] — and [`Self::with_format`]
/// and [`Self::with_color_space`] carry deviations from them, so a
/// capability stays a truthful statement. The constructors are plain values,
/// available on every target: a source declares what it can deliver,
/// whatever platform it builds on.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct SourceCapabilities {
    /// Every representation the source may deliver. [`Self::new`] keeps the
    /// caller's set as given; `source::SourceCapabilities::default()` and
    /// [`Self::readback`] are the CPU-readback declaration.
    pub kinds: FrameKinds,
    /// The representation the source prefers: the zero-copy one when the
    /// platform offers it.
    pub preferred: PresentMode,
    /// The texel format of the preferred representation; readback frames
    /// are always [`FrameFormat::Rgba8`].
    pub format: FrameFormat,
    /// The color space the frames are authored in.
    pub color_space: ColorSpace,
    /// How the target's alpha composes with what is behind the viewport.
    pub alpha: AlphaMode,
}

impl SourceCapabilities {
    /// Declares what a source can deliver, exactly as given.
    ///
    /// A CPU source passes [`FrameKinds::READBACK`]; a native GPU source
    /// passes its platform's zero-copy kind. Apple and Windows presenters
    /// accept only the platform's zero-copy frame, so a readback declaration
    /// there describes no frame that build can carry; Linux's GTK presenter
    /// accepts both DMA-BUF frames and readback frames.
    pub fn new(
        kinds: FrameKinds,
        preferred: PresentMode,
        format: FrameFormat,
        color_space: ColorSpace,
    ) -> Self {
        Self {
            kinds,
            preferred,
            format,
            color_space,
            alpha: AlphaMode::Opaque,
        }
    }

    /// The standard declaration of a CPU-readback source: RGBA8, sRGB —
    /// [`Default::default()`] spelled as a capability.
    pub fn readback() -> Self {
        Self::default()
    }

    /// The macOS standard: an IOSurface preferred, BGRA8, sRGB. A source
    /// that delivers CPU pixels on macOS declares [`Self::readback`]
    /// instead (the framework uploads them).
    pub fn iosurface() -> Self {
        Self::new(
            FrameKinds::IOSURFACE,
            PresentMode::IoSurface,
            FrameFormat::Bgra8,
            ColorSpace::Srgb,
        )
    }

    /// The Windows standard: a shared texture preferred, RGBA8, sRGB. A
    /// source that delivers CPU pixels on Windows declares
    /// [`Self::readback`] instead (the framework uploads them).
    pub fn shared_texture() -> Self {
        Self::new(
            FrameKinds::SHARED_TEXTURE,
            PresentMode::SharedTexture,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
        )
    }

    /// The Linux DMA-BUF standard: a DMA-BUF preferred, RGBA8, sRGB.
    ///
    /// The CPU-readback kind stays in the set: the GTK presenter accepts
    /// `Frame::Readback`, and a Vulkan device that cannot export DMA-BUF
    /// images falls back to the same portable path.
    pub fn dma_buf() -> Self {
        Self::new(
            FrameKinds::DMA_BUF.union(FrameKinds::READBACK),
            PresentMode::DmaBuf,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
        )
    }

    /// The web standard: a host-owned `<canvas>` preferred, RGBA8, sRGB.
    ///
    /// The CPU-readback kind stays in the set: a view attached without a
    /// canvas (no `web.host`, so no `nsh-render.surface` component) falls
    /// back to the stage 1 PNG path.
    pub fn webgpu_canvas() -> Self {
        Self::new(
            FrameKinds::WEBGPU_CANVAS.union(FrameKinds::READBACK),
            PresentMode::WebGpuCanvas,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
        )
    }

    /// Deviates from the constructor's texel format.
    pub fn with_format(mut self, format: FrameFormat) -> Self {
        self.format = format;
        self
    }

    /// Deviates from the constructor's color space.
    pub fn with_color_space(mut self, color_space: ColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Deviates from the constructor's alpha mode.
    pub fn with_alpha(mut self, alpha: AlphaMode) -> Self {
        self.alpha = alpha;
        self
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

/// One view's end of a renderer: the control channel the host drives.
///
/// The methods are state, not messages — a host writes them and the source
/// reads the same values, so no control change can be lost to a full
/// channel. They arrive on whichever thread the host calls from.
///
/// The required three — [`set_visible`](Self::set_visible),
/// [`resize`](Self::resize) and [`shutdown`](Self::shutdown) — gate
/// production: a source that ignores them renders at the wrong size or
/// never stops, the failures a default would hide. The three defaulted
/// methods refine a loop, and the binding already carries the initial size
/// and scale, so a source with no use for them writes nothing.
pub trait SourceView: Send + Sync + 'static {
    /// Reports whether the viewport is visible. While it is not, the view
    /// receives no work: no ticks for a driven source, and a pushing source
    /// must not produce for it.
    fn set_visible(&self, visible: bool);

    /// Changes the physical target size. A zero-sized view receives no
    /// work.
    fn resize(&self, size: PhysicalSize);

    /// Detaches the view: the source stops producing for it, without
    /// joining its loop on the caller's thread.
    fn shutdown(&self);

    /// Enables or disables continuous production (`false`: on demand — a
    /// driven source renders a tick only when dirty, a pushing source
    /// presents only when its content changed). The default is a no-op: a
    /// source without an on-demand mode writes nothing.
    fn set_continuous(&self, continuous: bool) {
        let _ = continuous;
    }

    /// Sets the viewport's frame-rate cap in frames per second (`None`:
    /// the source-level fallback). The default is a no-op.
    fn set_frame_rate(&self, rate: Option<u32>) {
        let _ = rate;
    }

    /// Sets the viewport's scale factor: how many physical texels one
    /// logical point covers. The default is a no-op; [`ViewBinding::scale`]
    /// carries the factor at attach.
    ///
    /// The host reports the *effective* factor — `display_scale ×
    /// render_scale` — so a scene that converts logical pointer positions to
    /// texels stays exact under a reduced or supersampled render scale.
    fn set_scale_factor(&self, scale: f32) {
        let _ = scale;
    }

    /// Sets the viewport's render scale alone (`1.0`: native resolution).
    ///
    /// The effective factor above already folds it in; this reports the raw
    /// value so statistics can name the scale the application asked for.
    /// The default is a no-op.
    fn set_render_scale(&self, scale: f32) {
        let _ = scale;
    }

    /// The application dropped its state or asked to start over (`reset`).
    ///
    /// The source forgets the state it derived from the updates the host
    /// dropped; the application resends its props next. This is a control
    /// signal, not an update: the default is a no-op, and a source with
    /// derived CPU state overrides it.
    fn reset(&self) {}

    /// Rebuilds whatever the source derives from its device (`recover`).
    ///
    /// A source that can recreate its device answers here; one that cannot
    /// keeps running. The default is a no-op.
    fn recover(&self) {}

    /// Asks for one frame (`capture`).
    ///
    /// An on-demand or paused source produces the frame a capture waits
    /// on: a driven source marks itself dirty for the next tick, a pushing
    /// source presents. Unlike [`Self::recover`] it resets no state and
    /// rebuilds no device. The default is a no-op.
    fn request_frame(&self) {}

    /// Reports that the presenter could not import a DMA-BUF frame (its
    /// renderer, display, format or modifier cannot composite it). A source
    /// that can produce CPU readback frames falls back to them for this
    /// view; the default ignores the signal.
    fn dmabuf_unsupported(&self) {}

    /// Reports that the presenter could not import a DMA-BUF of its current
    /// format and asks the source to switch to `alternate` before giving up
    /// on DMA-BUF. Returns `true` if the source accepted the format switch;
    /// the default returns `false` so the presenter immediately falls back to
    /// [`Self::dmabuf_unsupported`].
    fn fallback_dmabuf_format(&self, alternate: crate::FrameFormat) -> bool {
        let _ = alternate;
        false
    }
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
    /// Stage 2: the host's own target pool, when the presenter has one.
    ///
    /// A source attached with a pool renders into the host's slots — it
    /// acquires an [`crate::AcquiredTarget`], draws into
    /// [`crate::AcquiredTarget::handle`] and submits it back — instead of
    /// producing a [`crate::Frame`] of its own. `None` keeps the stage 1
    /// model: the source owns its presentation memory and presents through
    /// [`Self::outlet`].
    pub targets: Option<Arc<dyn crate::Targets>>,
}

/// One attached view: its control channel and, when the source asks for
/// it, its update channel.
pub struct AttachedView {
    /// The view's control channel; the host drives it until shutdown.
    pub view: Arc<dyn SourceView>,
    /// The view's update channel: props, commands and input, in order. Open
    /// to any source — the host forwards the same stream to whatever sink
    /// `attach` returned, scene or not. `None` has the host drop the
    /// updates it cannot deliver.
    pub updates: Option<UpdateSink>,
}

impl AttachedView {
    /// Attaches the view with no update channel: the host drops the
    /// updates it cannot deliver. [`Self::with_updates`] opens the channel.
    pub fn new(view: Arc<dyn SourceView>) -> Self {
        Self {
            view,
            updates: None,
        }
    }

    /// Opens the view's ordered update channel: props, commands and input
    /// reach `sink` in the order the view was sent them.
    pub fn with_updates(mut self, updates: UpdateSink) -> Self {
        self.updates = Some(updates);
        self
    }
}

/// Anything that can produce frames for a view.
///
/// This is the interface the platform hosts are written against: they know a
/// source by this contract and never by its renderer. A content-driven
/// backend crosses it through `nsh-render-runtime`'s `RuntimeSource`; a
/// renderer of its own implements it directly.
pub trait Renderer: Send + Sync + 'static {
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

    /// The credits the host puts on every view's [`crate::FrameOutlet`]:
    /// the depth of the target pool this source draws into, so a pushing
    /// source's backpressure matches the pool it produces into.
    ///
    /// The default is the contract's [`crate::TARGET_SLOTS`]. A backend
    /// whose pool depth is configurable (the wgpu backend's
    /// `WgpuOptions::slots`) reports the depth its workers build, so
    /// [`crate::FrameOutlet::credits`] and `RenderStats::pool_slots` agree
    /// for every view. A driven source never draws on the credits.
    fn outlet_credits(&self) -> usize {
        crate::TARGET_SLOTS
    }

    /// The target shape this source would like a host-owned pool to grant.
    ///
    /// The default derives the shape from [`Self::capabilities`] — its
    /// texel format, color space and alpha mode — and the pool depth from
    /// [`Self::outlet_credits`], so a source that declares what it produces
    /// and how deep its pipeline is needs no extra method. A presenter that
    /// builds a pool from the hint may still grant what it can show; the
    /// source reads the granted [`crate::TargetDescription`] from the pool.
    fn target_hint(&self) -> crate::TargetHint {
        let capabilities = self.capabilities();
        crate::TargetHint::new(
            capabilities.format,
            capabilities.color_space,
            capabilities.alpha,
            self.outlet_credits(),
        )
    }

    /// A diagnostics label, useful in log lines and statistics. The
    /// default hands out process-unique ids from a process-wide counter,
    /// so a bare source never writes it by hand; a backend that already
    /// owns a domain id keeps it.
    fn id(&self) -> u64 {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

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

    /// Whether a clock tick would produce work for this source.
    ///
    /// A driven source that is clean (no pending update, not continuous, no
    /// deferred frame and no pending readback) answers `false`; the
    /// platform's clock may then stop its display link until a wake
    /// listener fires. The default is `true`: a source of unknown demand
    /// keeps the clock running, so a bring-your-own renderer never loses a
    /// tick it meant to consume.
    fn needs_tick(&self) -> bool {
        true
    }

    /// Registers `listener` for demand changes — the source went from
    /// clean to needing ticks, or the application marked a view dirty from
    /// another thread. The platform's clock resumes its display link from
    /// it; returns the id for [`Self::remove_wake_listener`]. The default
    /// never registers.
    fn add_wake_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let _ = listener;
        0
    }

    /// Removes the wake listener with `id`.
    fn remove_wake_listener(&self, id: u64) {
        let _ = id;
    }

    /// Whether this source emits the authoritative per-frame
    /// [`crate::RenderEvent::Stats`] itself.
    ///
    /// A driven backend whose workers report once per presented frame
    /// answers `true`, so the platform presenter does not serialize a
    /// second, counters-free snapshot for the same frame. The default is
    /// `false`: a source that reports nothing else keeps the presenter's
    /// report.
    fn reports_frame_stats(&self) -> bool {
        false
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

    /// Hints the preferred SDR target format the platform presenter can import
    /// zero-copy (for example `Bgra8` on a Linux display that advertises
    /// `ARGB8888`/`XRGB8888` without `ABGR8888`/`XBGR8888`). Default is a no-op.
    fn prefer_target_format(&self, format: crate::FrameFormat) {
        let _ = format;
    }

    /// Hints the DRM format modifiers the Linux presenter's display advertises
    /// for DMA-BUF import (in preference order). Default is a no-op.
    #[cfg(target_os = "linux")]
    fn prefer_dmabuf_modifiers(&self, format: crate::FrameFormat, modifiers: &[u64]) {
        let _ = (format, modifiers);
    }

    /// Pins the source's device to the host window's adapter, so a shared
    /// texture can cross; returns the adapter the source will actually
    /// use. The default reports the pin unchanged (no device to move).
    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        luid
    }
}

#[cfg(test)]
mod tests;
