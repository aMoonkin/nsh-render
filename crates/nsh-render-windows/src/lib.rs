//! Win32/Direct2D native-component registration and the Windows presenter
//! for nsh-render.
//!
//! Every frame arrives as an asynchronous CPU readback
//! (`PresentMode::Readback`): one full-frame pixel copy per frame, with the
//! worker's RGBA8 pixels becoming a cached `ID2D1Bitmap1` that
//! `NativeComponent::draw` draws into the view's bounds. A shared-texture
//! presenter that avoids the copy is follow-up work. Off Windows this
//! crate is empty.
//!
//! The component brings its own frame clock: NSH's Windows host has no
//! display link a component could arm, so a thread of its own paces on the
//! compositor (`DwmFlush`, or a frame at 60 Hz without one) and calls
//! `WgpuDeviceDomain::tick` while the window paints.

#![cfg(target_os = "windows")]

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub use nsh_platform_windows::Components;
use nsh_platform_windows::windows::Win32::Graphics::Dwm::DwmFlush;
use nsh_platform_windows::{
    ComponentContext, NativeComponent, Wheel,
    windows::Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR,
            ID2D1Bitmap1, ID2D1DeviceContext,
        },
        Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
    },
};
use nsh_render::{FrameGate, Modifiers, PhysicalSize, RenderFrame, RenderInput, SceneUpdate};
use nsh_render_wgpu::{RenderEvent, WgpuDeviceDomain, WgpuFrame, WgpuHandle, WgpuScene};
use serde_json::{Value as JsonValue, json};

/// How long after the last `draw` the clock keeps ticking. A window that
/// stops painting — minimized, covered by another window, or on a locked
/// session — stops driving its worker; the first paint after that starts it
/// again. NSH's Windows host gives a component no visibility callback, so
/// `draw` (which the window calls per painted frame) is the only signal.
const IDLE: Duration = Duration::from_millis(500);

/// Registers a wgpu scene as an NSH native component.
pub fn register_wgpu<S, F>(
    components: &Components,
    name: &'static str,
    domain: WgpuDeviceDomain,
    make_scene: F,
) where
    S: WgpuScene,
    F: Fn() -> S + 'static,
{
    components.register(
        name,
        Rc::new(move |context| {
            Box::new(NativeRenderComponent::new(
                context,
                domain.clone(),
                &make_scene,
            ))
        }),
    );
}

struct NativeRenderComponent {
    handle: WgpuHandle,
    /// Set false before the worker shuts down: no frame callback may
    /// invalidate the window after that.
    alive: Arc<AtomicBool>,
    /// The newest frame the worker's callback accepted, taken by the next
    /// `draw`.
    latest: Arc<Mutex<Option<RenderFrame>>>,
    /// `draw`'s side: the trait hands out `&self` there, so the cached
    /// bitmap, the resize bookkeeping and the capture request live in a
    /// cell, touched from the window's thread only.
    state: RefCell<DrawState>,
    /// When the window last called `draw`: [`IDLE`] later the clock stops
    /// ticking, which is this component's only visibility signal.
    last_draw: Arc<Mutex<Option<Instant>>>,
}

impl NativeRenderComponent {
    fn new<S: WgpuScene>(
        context: ComponentContext,
        domain: WgpuDeviceDomain,
        make_scene: &dyn Fn() -> S,
    ) -> Self {
        let alive = Arc::new(AtomicBool::new(true));
        let latest: Arc<Mutex<Option<RenderFrame>>> = Arc::new(Mutex::new(None));
        let last_draw: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let frame_sink = Arc::new({
            let context = context.clone();
            let alive = alive.clone();
            let latest = latest.clone();
            let gate = Mutex::new(FrameGate::default());
            move |frame: WgpuFrame| {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                let frame = match frame {
                    WgpuFrame::Readback(frame) => frame,
                    // The worker's targets produce a surface only on Apple
                    // platforms, where `WgpuFrame::Surface` exists; on
                    // Windows every frame is a readback.
                    #[cfg(target_vendor = "apple")]
                    WgpuFrame::Surface { .. } => {
                        log::warn!("nsh-render-windows: cannot present a surface frame");
                        return;
                    }
                };
                // A frame from a superseded device generation must never
                // reach the window: drop it at the sink.
                let current = gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .accept(frame.serial, frame.generation);
                if !current {
                    return;
                }
                *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
                context.redraw();
            }
        });
        let business_context = context.clone();
        let error_context = context.clone();
        let stats_context = context.clone();
        let event_sink = Arc::new(move |event: RenderEvent| match event {
            RenderEvent::Business { name, data } => business_context.emit(&name, data),
            RenderEvent::Error(error) => error_context.emit(
                "error",
                json!({ "code": error.code, "message": error.message }),
            ),
            RenderEvent::Stats(stats) => {
                stats_context.emit("frameStats", nsh_render::stats_json(stats));
            }
            _ => {}
        });
        let handle = domain.spawn(make_scene(), frame_sink, event_sink);
        // The frame clock: one thread per viewport (the domain fans one
        // tick out to every worker of a vsync, so several clocks cost no
        // extra worker wakeups). It stops with the component; the thread is
        // never joined, so dropping a viewport never blocks the window.
        {
            let domain = domain.clone();
            let alive = alive.clone();
            let last_draw = last_draw.clone();
            thread::Builder::new()
                .name("nsh-render clock".into())
                .spawn(move || {
                    let start = Instant::now();
                    let mut previous = 0.0_f64;
                    while alive.load(Ordering::Acquire) {
                        // SAFETY: `DwmFlush` takes no arguments and only
                        // waits for the compositor's next frame; without a
                        // compositor (a locked or session-0 desktop) it
                        // fails at once and the fallback paces a frame at
                        // 60 Hz.
                        if unsafe { DwmFlush() }.is_err() {
                            thread::sleep(Duration::from_secs_f64(1.0 / 60.0));
                        }
                        let now = start.elapsed().as_secs_f64();
                        let interval = now - previous;
                        previous = now;
                        let painting = last_draw
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_some_and(|at| at.elapsed() < IDLE);
                        if painting {
                            domain.tick(now, interval);
                        }
                    }
                })
                .expect("create the render clock thread");
        }
        // `NSH_RENDER_CAPTURE` writes one presented frame as a PNG: with no
        // desktop session it is the only way to verify a real run.
        // `NSH_RENDER_CAPTURE_AFTER=<serial>` delays the capture past the
        // first frames (default 8), so a run can capture a settled or a
        // recovered viewport instead of the startup one.
        let capture = std::env::var_os("NSH_RENDER_CAPTURE").map(|path| {
            let after = std::env::var_os("NSH_RENDER_CAPTURE_AFTER")
                .and_then(|after| after.to_str().map(str::to_owned))
                .and_then(|after| after.parse::<u64>().ok())
                .filter(|after| *after >= 1)
                .unwrap_or(8);
            (PathBuf::from(path), after)
        });
        Self {
            handle,
            alive,
            latest,
            last_draw,
            state: RefCell::new(DrawState {
                capture,
                ..DrawState::default()
            }),
        }
    }
}

impl Drop for NativeRenderComponent {
    fn drop(&mut self) {
        // No frame callback may invalidate the window after this.
        self.alive.store(false, Ordering::Release);
        self.handle.shutdown();
    }
}

impl NativeComponent for NativeRenderComponent {
    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        // The window is painting: the clock keeps ticking for [`IDLE`].
        *self.last_draw.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let mut state = self.state.borrow_mut();
        // The context's DPI names the window's scale: 96 DPI is scale 1.
        let mut dpi_x = 0.0;
        let mut dpi_y = 0.0;
        // SAFETY: a COM call on the live context through valid out pointers.
        unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
        let scale = match dpi_x / 96.0 {
            scale if scale.is_finite() && scale > 0.0 => scale,
            _ => 1.0,
        };
        let physical = PhysicalSize::new(
            (size.0 * scale).round().max(0.0) as u32,
            (size.1 * scale).round().max(0.0) as u32,
        );
        let resized = (physical, scale.to_bits());
        if state.resized != Some(resized) {
            self.handle.set_scale_factor(scale);
            self.handle.resize(physical);
            state.resized = Some(resized);
        }
        // The newest delivered frame becomes the cached bitmap. A device
        // restart changes the generation: drop the old generation's bitmap
        // before building the new frame's, so a failed build never shows
        // the old generation.
        let frame = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(frame) = frame {
            if state
                .bitmap
                .as_ref()
                .is_some_and(|cached| cached.generation != frame.generation)
            {
                state.bitmap = None;
            }
            if let Some(bitmap) = frame_bitmap(dc, &frame, scale) {
                state.bitmap = Some(CachedBitmap {
                    bitmap,
                    generation: frame.generation,
                });
            }
            let capture = state.capture.take_if(|(_, after)| frame.serial >= *after);
            if let Some((path, _)) = capture {
                capture_frame(&path, &frame);
            }
        }
        let Some(cached) = &state.bitmap else {
            return;
        };
        let dest = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: size.0,
            bottom: size.1,
        };
        // SAFETY: a COM call on the live context with a live bitmap. After
        // a resize the old frame stretches across `size` until the worker's
        // first frame at the new size arrives (the macOS layer's resize
        // gravity does the same).
        unsafe {
            dc.DrawBitmap(
                &cached.bitmap,
                Some(&dest),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
        }
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name == "paused" {
            self.handle
                .set_continuous(!value.and_then(JsonValue::as_bool).unwrap_or(false));
        } else if name == "frameRate" {
            // The viewport's frame-rate cap (`None`: the domain-level
            // `WgpuOptions::frame_rate` fallback).
            let rate = value
                .and_then(JsonValue::as_f64)
                .map(|rate| rate.round() as u32)
                .filter(|rate| *rate >= 1);
            self.handle.set_frame_rate(rate);
        }
        self.handle.update(SceneUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        self.handle.update(SceneUpdate::Command {
            name: name.into(),
            args: args.clone(),
        });
    }

    fn set_animated_number(&mut self, name: &str, value: f64) {
        self.handle.update(SceneUpdate::AnimatedNumber {
            name: name.into(),
            value,
        });
    }

    fn set_animated_color(&mut self, name: &str, value: u32) {
        self.handle.update(SceneUpdate::AnimatedColor {
            name: name.into(),
            value,
        });
    }

    fn wheel(&mut self, event: &Wheel) -> bool {
        self.handle.update(SceneUpdate::Input(RenderInput::Scroll {
            position: [event.x, event.y],
            delta: [event.dx, event.dy],
            precise: event.precise,
            modifiers: Modifiers {
                shift: event.shift,
                control: event.ctrl,
                alt: event.alt,
                // The wheel event carries no meta bit.
                meta: false,
            },
        }));
        true
    }
}

#[derive(Default)]
struct DrawState {
    /// The physical size and scale (in bits) last sent to the worker.
    resized: Option<(PhysicalSize, u32)>,
    /// The cached frame bitmap.
    bitmap: Option<CachedBitmap>,
    /// The capture path and the frame serial to capture from, taken once
    /// written.
    capture: Option<(PathBuf, u64)>,
}

struct CachedBitmap {
    bitmap: ID2D1Bitmap1,
    /// The device generation that produced the frame the bitmap holds.
    generation: u64,
}

/// Builds the cached bitmap of one readback frame on the window's context.
///
/// The readback is tightly packed, non-premultiplied RGBA8 of an opaque
/// viewport, so the bitmap's `D2D1_ALPHA_MODE_IGNORE` treats it as opaque
/// regardless of the alpha bytes; its DPI is the window's (`96 * scale`),
/// so the physical-pixel bitmap covers `size` points.
fn frame_bitmap(dc: &ID2D1DeviceContext, frame: &RenderFrame, scale: f32) -> Option<ID2D1Bitmap1> {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        log::warn!(
            "nsh-render-windows: a frame of {} bytes does not fill {width}x{height} RGBA8",
            frame.pixels.len()
        );
        return None;
    }
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: a COM call on the live context nsh draws with.
    let bitmap = unsafe {
        dc.CreateBitmap(
            D2D_SIZE_U {
                width: frame.size.width,
                height: frame.size.height,
            },
            None,
            0,
            &properties,
        )
    };
    let bitmap = match bitmap {
        Ok(bitmap) => bitmap,
        Err(error) => {
            log::warn!("nsh-render-windows: cannot create the frame bitmap: {error}");
            return None;
        }
    };
    // SAFETY: the bitmap is `frame.size` of RGBA8 and the tightly packed
    // source holds exactly that many bytes.
    if let Err(error) =
        unsafe { bitmap.CopyFromMemory(None, frame.pixels.as_ptr().cast(), frame.size.width * 4) }
    {
        log::warn!("nsh-render-windows: cannot fill the frame bitmap: {error}");
        return None;
    }
    Some(bitmap)
}

/// Writes one readback frame as a PNG at `path`: `RenderFrame.size` is in
/// physical pixels and `pixels` is tightly packed RGBA8.
fn capture_frame(path: &std::path::Path, frame: &RenderFrame) {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        log::warn!("nsh-render-windows: cannot capture a frame with no RGBA8 pixels");
        return;
    }
    let mut encoded = Vec::new();
    let encoded_result = (|| -> Result<(), png::EncodingError> {
        let mut encoder = png::Encoder::new(&mut encoded, frame.size.width, frame.size.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&frame.pixels)
    })();
    match encoded_result {
        Ok(()) => match std::fs::write(path, &encoded) {
            Ok(()) => log::info!("wrote the frame capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        Err(error) => log::warn!("cannot encode the frame capture as PNG: {error}"),
    }
}
