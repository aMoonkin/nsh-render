//! The browser half of the web target pool: the canvas registry, the pool a
//! presenter attaches to a source, and the leases sources draw through.
//!
//! Everything here runs on the browser's one WebAssembly thread, so the
//! `Send + Sync` bounds the contract places on a pool and its leases are
//! satisfied by explicit unsafe impls with that reason, never by real
//! cross-thread movement.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, EventSink, FrameFormat, PhysicalSize, RenderError,
    RenderEvent, TargetCompletion, TargetDescription, TargetHandle, TargetLease, TargetSync,
    Targets,
    protocol::{CaptureCommand, capture_ready_json, events},
};
use wasm_bindgen::{Clamped, JsCast};
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, ImageData};

use super::{TargetExtent, WebTargetBacking, canvas_target_stats, cpu_target_stats};
use crate::png::png_bytes_with_alpha;

/// Allocates the opaque ids a source resolves back to its canvas.
static NEXT_SURFACE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The canvases the presenter has attached, by surface id. The runtime
    /// resolves a [`TargetHandle::WebCanvas`] to its element through this
    /// map; the pool removes its entry when it is dropped.
    static SURFACE_CANVASES: RefCell<HashMap<u64, HtmlCanvasElement>> =
        RefCell::new(HashMap::new());
    /// Capture requests waiting for the next frame of one surface. The
    /// presenter queues them here; the runtime (a GPU canvas) or the pool (a
    /// CPU canvas) answers them from the frame it is about to present.
    static SURFACE_CAPTURES: RefCell<HashMap<u64, Vec<CaptureCommand>>> =
        RefCell::new(HashMap::new());
}

/// The canvas a source's surface id names, cloned for the runtime.
///
/// A bring-your-own-renderer WebGPU/WebGL source resolves a
/// [`TargetHandle::WebCanvas`] with this function; it is public precisely so
/// an external renderer built against `nsh-render-web --no-default-features`
/// can reach the element the presenter attached. `None` when no live pool
/// owns `surface_id`.
pub fn canvas_for_surface(surface_id: u64) -> Option<HtmlCanvasElement> {
    SURFACE_CANVASES.with(|canvases| canvases.borrow().get(&surface_id).cloned())
}

/// Holds one capture request until the surface's next frame answers it.
pub(crate) fn queue_capture(surface_id: u64, command: CaptureCommand) {
    SURFACE_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .entry(surface_id)
            .or_default()
            .push(command);
    });
}

/// Takes every capture request waiting on `surface_id`, in request order.
pub(crate) fn take_captures(surface_id: u64) -> Vec<CaptureCommand> {
    SURFACE_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .remove(&surface_id)
            .unwrap_or_default()
    })
}

/// The presenter's host-owned pool for one attached view.
///
/// Cheap to clone: a clone shares the same canvas, buffer and counters, so
/// the presenter can keep one reference for resize and put another in the
/// view binding.
#[derive(Clone)]
pub(crate) struct WebTargetPool {
    inner: Arc<PoolInner>,
}

/// The storage one pool generation presents through.
///
/// A source's preferred presentation mode picks exactly one backing, so the
/// pool dispatches on a single value instead of a set of mutually exclusive
/// `Option`s: a WebGPU canvas holds no 2D context, and a CPU canvas always
/// has one.
enum PoolBacking {
    /// A browser `<canvas>` the runtime configures a WebGPU surface over.
    WebGpu,
    /// A browser 2D canvas the pool fills with `putImageData`.
    Cpu2d {
        context: CanvasRenderingContext2d,
        /// The reusable RGBA8 buffer a CPU source writes into. It travels
        /// with its lease while a frame is acquired, so two writers can never
        /// alias one buffer and steady-state frames allocate nothing.
        pixels: Mutex<Option<Vec<u8>>>,
    },
}

struct PoolInner {
    surface_id: u64,
    backing: PoolBacking,
    canvas: HtmlCanvasElement,
    extent: Mutex<TargetExtent>,
    /// Whether the one target slot is currently leased. A one-slot pool
    /// hands out nothing while a lease is outstanding, exactly as the native
    /// pools do, so a re-entrant or concurrent `acquire` cannot allocate a
    /// second buffer the first lease would alias.
    borrowed: AtomicBool,
    alpha: AlphaMode,
    events: EventSink,
    /// Whether this pool reports `frameStats` itself (a source that does not
    /// report its own). A worker-backed source reports and the pool stays
    /// silent, so one frame is never counted twice.
    reports_stats: bool,
    /// The viewport's render scale, for the statistics.
    render_scale: AtomicU32,
    /// The presentation serial; `displayed` in the statistics.
    serial: AtomicU64,
    /// The measured presentation rate.
    rate: Mutex<RateWindow>,
}

/// One diagnostic second of CPU presentation.
struct RateWindow {
    opened_at: f64,
    frames: u64,
    rate: f32,
}

impl RateWindow {
    fn new(now: f64) -> Self {
        Self {
            opened_at: now,
            frames: 0,
            rate: 0.0,
        }
    }

    /// Records one frame and returns the current measured rate.
    fn record(&mut self, now: f64) -> f32 {
        self.frames += 1;
        let elapsed = now - self.opened_at;
        if elapsed >= 1000.0 {
            self.rate = (self.frames as f64 * 1000.0 / elapsed) as f32;
            self.opened_at = now;
            self.frames = 0;
        }
        self.rate
    }
}

impl WebTargetPool {
    /// Builds the pool for `canvas`, choosing the backing from `capabilities`.
    ///
    /// `None` when a CPU canvas has no 2D context (the presenter then keeps
    /// the stage 1 path); a WebGPU canvas needs no context here — the runtime
    /// creates it when it configures the surface.
    pub(crate) fn new(
        canvas: HtmlCanvasElement,
        capabilities: nsh_render_core::SourceCapabilities,
        size: PhysicalSize,
        events: EventSink,
        reports_stats: bool,
        render_scale: f32,
    ) -> Option<Self> {
        let backing = match WebTargetBacking::for_source(capabilities) {
            WebTargetBacking::WebGpu => PoolBacking::WebGpu,
            WebTargetBacking::Cpu2d => {
                let context = canvas.get_context("2d").ok().flatten()?;
                let context = context.dyn_into::<CanvasRenderingContext2d>().ok()?;
                PoolBacking::Cpu2d {
                    context,
                    pixels: Mutex::new(None),
                }
            }
        };
        let surface_id = NEXT_SURFACE_ID.fetch_add(1, Ordering::Relaxed);
        SURFACE_CANVASES.with(|canvases| {
            canvases.borrow_mut().insert(surface_id, canvas.clone());
        });
        if !size.is_empty() {
            canvas.set_width(size.width.max(1));
            canvas.set_height(size.height.max(1));
        }
        let now = now_ms();
        Some(Self {
            inner: Arc::new(PoolInner {
                surface_id,
                backing,
                canvas,
                extent: Mutex::new(TargetExtent::new(size)),
                borrowed: AtomicBool::new(false),
                alpha: capabilities.alpha,
                events,
                reports_stats,
                render_scale: AtomicU32::new(render_scale.to_bits()),
                serial: AtomicU64::new(0),
                rate: Mutex::new(RateWindow::new(now)),
            }),
        })
    }

    /// The opaque id the runtime resolves to this pool's canvas.
    pub(crate) fn surface_id(&self) -> u64 {
        self.inner.surface_id
    }

    /// Changes the extent, bumping the pool generation when it moved.
    ///
    /// The canvas's intrinsic size follows the new extent before the source
    /// is resized, so the first frame at the new size already lands in a
    /// canvas of that size.
    pub(crate) fn resize(&self, size: PhysicalSize) {
        let mut extent = self
            .inner
            .extent
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !extent.resize(size) {
            return;
        }
        if !size.is_empty() {
            self.inner.canvas.set_width(size.width.max(1));
            self.inner.canvas.set_height(size.height.max(1));
        }
    }

    /// Updates the render scale the CPU statistics report.
    pub(crate) fn set_render_scale(&self, scale: f32) {
        self.inner
            .render_scale
            .store(scale.to_bits(), Ordering::Relaxed);
    }
}

impl PoolInner {
    fn extent(&self) -> TargetExtent {
        *self
            .extent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn size(&self) -> PhysicalSize {
        self.extent().size()
    }

    /// Returns a lease's buffer to the pool, keeping it only while its
    /// length still matches the extent (a resize invalidates it).
    fn restore_pixels(&self, pixels: Vec<u8>) {
        let PoolBacking::Cpu2d { pixels: slot, .. } = &self.backing else {
            return;
        };
        let len = rgba_bytes(self.size());
        if pixels.len() == len {
            *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(pixels);
        }
    }

    /// Writes one CPU frame into the canvas and reports it.
    fn present_cpu(&self, pixels: &[u8], size: PhysicalSize, generation: u64) {
        let PoolBacking::Cpu2d { context, .. } = &self.backing else {
            return;
        };
        match ImageData::new_with_u8_clamped_array_and_sh(Clamped(pixels), size.width, size.height)
        {
            Ok(image) => {
                if let Err(error) = context.put_image_data(&image, 0.0, 0.0) {
                    (self.events)(RenderEvent::Error(RenderError::new(
                        nsh_render_core::protocol::codes::INVALID_OPERATION,
                        format!("cannot write the frame into the canvas: {error:?}"),
                    )));
                    return;
                }
            }
            Err(error) => {
                (self.events)(RenderEvent::Error(RenderError::new(
                    nsh_render_core::protocol::codes::INVALID_OPERATION,
                    format!("cannot allocate the canvas image: {error:?}"),
                )));
                return;
            }
        }
        self.answer_captures(size, pixels);
        if !self.reports_stats {
            return;
        }
        let serial = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let mut stats = cpu_target_stats(size, serial, generation);
        stats.render_scale = f32::from_bits(self.render_scale.load(Ordering::Relaxed));
        stats.effective_rate = self
            .rate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .record(now_ms());
        (self.events)(RenderEvent::Stats(stats));
    }

    /// Answers any capture queued for this surface from the frame just
    /// written; normal frames encode no PNG at all.
    fn answer_captures(&self, size: PhysicalSize, pixels: &[u8]) {
        let commands = take_captures(self.surface_id);
        if commands.is_empty() {
            return;
        }
        match png_bytes_with_alpha(size.width, size.height, pixels, self.alpha) {
            Ok(png) => {
                for command in commands {
                    (self.events)(RenderEvent::Business {
                        name: events::CAPTURE_READY.into(),
                        data: capture_ready_json(
                            command.request_id,
                            size.width,
                            size.height,
                            None,
                            Some(&png),
                        ),
                    });
                }
            }
            Err(error) => (self.events)(RenderEvent::Error(error)),
        }
    }
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        SURFACE_CANVASES.with(|canvases| {
            canvases.borrow_mut().remove(&self.surface_id);
        });
        SURFACE_CAPTURES.with(|captures| {
            captures.borrow_mut().remove(&self.surface_id);
        });
    }
}

// SAFETY: WebAssembly here is single-threaded: the browser runs every access
// on its one thread, so the `web_sys` handles inside never cross a thread
// boundary. The contract's `Send + Sync` bounds guard movement that cannot
// occur on this target; the runtime marks its wgpu handles the same way.
unsafe impl Send for WebTargetPool {}
// SAFETY: as above.
unsafe impl Sync for WebTargetPool {}

impl Targets for WebTargetPool {
    fn description(&self) -> TargetDescription {
        let extent = self.inner.extent();
        TargetDescription::new(
            extent.generation(),
            extent.size(),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            self.inner.alpha,
            1,
            1,
        )
    }

    fn acquire(&self) -> Option<AcquiredTarget> {
        let extent = self.inner.extent();
        let size = extent.size();
        if size.is_empty() {
            return None;
        }
        // The pool has one slot: while a lease holds it, a second acquire
        // must not allocate another buffer over the same canvas. The native
        // pools borrow their slots the same way.
        if self
            .inner
            .borrowed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        match &self.inner.backing {
            PoolBacking::WebGpu => Some(AcquiredTarget::new(
                extent.generation(),
                0,
                size,
                Box::new(WebCanvasLease {
                    inner: Arc::clone(&self.inner),
                }),
            )),
            PoolBacking::Cpu2d { pixels, .. } => {
                let len = rgba_bytes(size);
                let mut slot = pixels.lock().unwrap_or_else(|error| error.into_inner());
                let pixels = match slot.take() {
                    Some(buffer) if buffer.len() == len => buffer,
                    _ => vec![0; len],
                };
                drop(slot);
                Some(AcquiredTarget::new(
                    extent.generation(),
                    0,
                    size,
                    Box::new(Cpu2dLease {
                        inner: Arc::clone(&self.inner),
                        pixels,
                        size,
                    }),
                ))
            }
        }
    }
}

/// A WebGPU canvas lease: the source resolves the surface id and presents
/// into it.
struct WebCanvasLease {
    inner: Arc<PoolInner>,
}

// SAFETY: WebAssembly here is single-threaded; see `WebTargetPool`.
unsafe impl Send for WebCanvasLease {}

impl TargetLease for WebCanvasLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        TargetHandle::WebCanvas {
            surface_id: self.inner.surface_id,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let this = *self;
        // The lease is consumed either way: free the pool's one slot.
        this.inner.borrowed.store(false, Ordering::Release);
        if !matches!(completion.sync, TargetSync::Ready) {
            return Err(RenderError::invalid(
                "the web presenter accepts only a synchronously ready canvas target",
            ));
        }
        // The surface was presented by the runtime before it submitted; a
        // worker-backed source reports its own statistics, so the pool only
        // has to report for a source that does not.
        if this.inner.reports_stats {
            let size = this.inner.size();
            let serial = this.inner.serial.fetch_add(1, Ordering::Relaxed) + 1;
            let mut stats = canvas_target_stats(size, serial, completion.source_generation);
            stats.render_scale = f32::from_bits(this.inner.render_scale.load(Ordering::Relaxed));
            stats.effective_rate = this
                .inner
                .rate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .record(now_ms());
            (this.inner.events)(RenderEvent::Stats(stats));
        }
        Ok(())
    }

    fn release(self: Box<Self>) {
        // A GPU canvas owns no lease state: freeing the slot is the whole
        // release.
        self.inner.borrowed.store(false, Ordering::Release);
    }
}

/// A CPU canvas lease: the source writes its rows into `pixels` and the pool
/// writes the finished buffer into the canvas.
struct Cpu2dLease {
    inner: Arc<PoolInner>,
    pixels: Vec<u8>,
    size: PhysicalSize,
}

// SAFETY: WebAssembly here is single-threaded; see `WebTargetPool`.
unsafe impl Send for Cpu2dLease {}

impl TargetLease for Cpu2dLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        TargetHandle::CpuPixels {
            bytes: &mut self.pixels,
            padded_bytes_per_row: self.size.width * 4,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let this = *self;
        // The lease is consumed either way: free the pool's one slot.
        this.inner.borrowed.store(false, Ordering::Release);
        if !matches!(completion.sync, TargetSync::Ready) {
            this.inner.restore_pixels(this.pixels);
            return Err(RenderError::invalid(
                "the web presenter accepts only a synchronously ready CPU target",
            ));
        }
        if this.size != this.inner.size() {
            // A resize landed between acquire and submit: the rows belong to
            // the old extent, so return the buffer unused instead of shearing
            // them into the new canvas.
            this.inner.restore_pixels(this.pixels);
            return Err(RenderError::invalid(
                "the view resized while the CPU target was acquired",
            ));
        }
        this.inner
            .present_cpu(&this.pixels, this.size, completion.source_generation);
        this.inner.restore_pixels(this.pixels);
        Ok(())
    }

    fn release(self: Box<Self>) {
        let this = *self;
        this.inner.borrowed.store(false, Ordering::Release);
        this.inner.restore_pixels(this.pixels);
    }
}

/// The RGBA8 byte count of one `size` target.
fn rgba_bytes(size: PhysicalSize) -> usize {
    size.width as usize * size.height as usize * 4
}

/// The browser's monotonic clock, in milliseconds.
fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |performance| performance.now())
}
