//! The main-thread presenter: IOSurface/CGImage layer contents.
//!
//! Every layer mutation runs inside `quiet` — a Core Animation transaction
//! with implicit actions disabled — so swapping a frame's contents never
//! starts a cross-fade; the new surface appears on the next frame exactly as
//! the renderer produced it.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_apple::RetainedSurface;
use nsh_render_apple::capture::png_from_retained;
use nsh_render_core::{
    AlphaMode, EventSink, Frame, FrameDelivery, PresentMode, RenderEvent, RenderStats,
    SharedSurface,
    protocol::{CaptureCommand, capture_ready_json, events},
};
use objc2::{DefinedClass, rc::Retained, runtime::AnyObject};
use objc2_quartz_core::CATransaction;

use crate::capture::capture_frame;
use crate::view::NativeRenderView;

/// Runs `f` inside a Core Animation transaction that disables implicit
/// actions, so a layer property change (contents, contentsScale, …) takes
/// effect immediately instead of animating.
pub(crate) fn quiet<R>(f: impl FnOnce() -> R) -> R {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    let result = f();
    CATransaction::commit();
    result
}

#[derive(Clone)]
pub(crate) struct MainThreadPresenter {
    address: usize,
    pub(crate) alive: Arc<AtomicBool>,
    /// Where the per-frame statistics go.
    events: EventSink,
    /// Capture requests waiting for the next presented frame.
    captures: Arc<Mutex<Vec<CaptureCommand>>>,
    /// Whether the presenter reports statistics. A driven source's worker
    /// emits the authoritative snapshot once per presented frame; a pushing
    /// source has no worker, so the presenter reports for it. Emitting from
    /// both paths would serialize `frameStats` twice for every frame.
    reports_stats: bool,
    /// The granted target's bytes per texel, for `targetBytes` (4 for SDR,
    /// 8 for an HDR half-float surface).
    bytes_per_texel: u32,
    /// The presented target's alpha mode, for capture normalization.
    alpha: AlphaMode,
}

impl MainThreadPresenter {
    pub(crate) fn new(
        view: &NativeRenderView,
        events: EventSink,
        reports_stats: bool,
        bytes_per_texel: u32,
        alpha: AlphaMode,
    ) -> Self {
        Self {
            address: view as *const NativeRenderView as usize,
            alive: Arc::new(AtomicBool::new(true)),
            events,
            captures: Arc::new(Mutex::new(Vec::new())),
            reports_stats,
            bytes_per_texel,
            alpha,
        }
    }

    /// Queues one capture: the next presented frame answers it with one
    /// `captureReady` (or `error`).
    pub(crate) fn request_capture(&self, command: CaptureCommand) {
        self.captures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(command);
    }

    /// Reports one event through the host's sink (a malformed capture
    /// command, say).
    pub(crate) fn report(&self, event: RenderEvent) {
        (self.events)(event);
    }

    pub(crate) fn present(self, delivery: FrameDelivery, retained: Option<RetainedSurface>) {
        // The frame sink already gated the generation; a queued delivery
        // can still outlive the component, so the liveness check stays.
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: the liveness check above runs on the main queue, where the
        // component drops and sets `alive` false; the address names the view
        // that host owns. Retaining it here keeps the view alive across every
        // event callback below, even if one re-entrantly unmounts the host.
        let Some(view) = (unsafe { Retained::retain(self.address as *mut NativeRenderView) })
        else {
            return;
        };
        present(&self, &view, delivery, retained);
    }
}

// SAFETY: the address is only dereferenced by `present` on the main queue;
// cross-thread access to this value is limited to cloning and the alive flag.
unsafe impl Send for MainThreadPresenter {}
// SAFETY: the same main-queue-only dereference rule permits sharing the value.
unsafe impl Sync for MainThreadPresenter {}

fn present(
    presenter: &MainThreadPresenter,
    view: &NativeRenderView,
    mut delivery: FrameDelivery,
    retained: Option<RetainedSurface>,
) {
    let serial = delivery.serial();
    // The delivery is borrowed here and dropped at the end of the call:
    // that drop is the release a renderer's backpressure waits on,
    // after the layer took the frame's contents.
    let size = delivery.frame.size();
    let mut presented = false;
    match &delivery.frame {
        #[cfg(feature = "readback-frames")]
        Frame::Readback(frame) => {
            present_readback(view, frame);
            presented = true;
        }
        Frame::Surface(surface) => {
            present_surface(view, surface);
            presented = true;
        }
        _ => {}
    }
    if presented {
        // The layer now holds this frame: the source may commit its slot as
        // the one on screen. A delivery the mailbox superseded never
        // reaches this point.
        delivery.confirm_presented();
    }
    if presenter.reports_stats {
        emit_stats(
            &presenter.events,
            &delivery,
            serial,
            size,
            presenter.bytes_per_texel,
            view.ivars().render_scale.get(),
        );
    }
    if !presenter.alive.load(Ordering::Acquire) {
        return;
    }
    answer_captures(
        &delivery.frame,
        retained.as_ref(),
        presenter.alpha,
        &presenter.captures,
        &presenter.events,
    );
    // The event and capture callbacks above can re-entrantly unmount the
    // host; the view is retained for this call, but a dead host has no
    // capture request left to match.
    if !presenter.alive.load(Ordering::Acquire) {
        return;
    }
    let capture = view
        .ivars()
        .capture
        .borrow_mut()
        .take_if(|capture| capture.wants(serial));
    if let Some(capture) = capture {
        capture_window(view, capture.path(), presenter.alpha);
    }
}

/// Answers every queued capture from the frame the layer just took.
///
/// The surface is still alive (the delivery and its retained surface are
/// borrowed for this call), so a zero-copy frame is captured from the exact
/// pixels that were shown.
fn answer_captures(
    frame: &Frame,
    retained: Option<&RetainedSurface>,
    alpha: AlphaMode,
    captures: &Mutex<Vec<CaptureCommand>>,
    sink: &EventSink,
) {
    let commands: Vec<CaptureCommand> = {
        let mut captures = captures.lock().unwrap_or_else(|e| e.into_inner());
        captures.drain(..).collect()
    };
    for command in commands {
        let captured = match (frame, retained) {
            (Frame::Surface(_), Some(retained)) => png_from_retained(retained, alpha),
            // SAFETY: the delivery and its retained surface keep the frame's
            // surface alive for this call.
            _ => unsafe { capture_frame(frame, alpha) },
        };
        match captured {
            Ok(captured) => {
                let (path, png) = match &command.path {
                    Some(path) => match std::fs::write(path, &captured.png) {
                        Ok(()) => (Some(path.as_str()), None),
                        Err(error) => {
                            (sink)(RenderEvent::Error(nsh_render_core::RenderError::invalid(
                                format!("capture: cannot write {path}: {error}"),
                            )));
                            continue;
                        }
                    },
                    None => (None, Some(captured.png.as_slice())),
                };
                (sink)(RenderEvent::Business {
                    name: events::CAPTURE_READY.into(),
                    data: capture_ready_json(
                        command.request_id,
                        captured.width,
                        captured.height,
                        path,
                        png,
                    ),
                });
            }
            Err(error) => (sink)(RenderEvent::Error(error)),
        }
    }
}

/// The `NSH_RENDER_CAPTURE` dump: the view's layer tree, written to `path`.
fn capture_window(view: &NativeRenderView, path: &std::path::Path, alpha: AlphaMode) {
    match crate::capture::capture_window(view, alpha) {
        Ok(png) => match std::fs::write(path, png) {
            Ok(()) => log::info!("wrote UIKit capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        Err(error) => log::warn!("cannot encode the UIKit capture as PNG: {error}"),
    }
}

/// Reports how this frame reached the screen: the zero-copy surface path,
/// the framework's upload for a CPU source, or a readback where the variant
/// exists.
fn emit_stats(
    events: &EventSink,
    delivery: &FrameDelivery,
    serial: u64,
    size: nsh_render_core::PhysicalSize,
    bytes_per_texel: u32,
    render_scale: f32,
) {
    let mut stats = frame_stats(
        &delivery.frame,
        serial,
        delivery.generation(),
        size,
        bytes_per_texel,
    );
    stats.render_scale = render_scale;
    (events)(RenderEvent::Stats(stats));
}

/// The statistics one presented frame reports: the ground truth of the
/// presentation path, which a capability cannot express.
pub(crate) fn frame_stats(
    frame: &Frame,
    serial: u64,
    generation: u64,
    size: nsh_render_core::PhysicalSize,
    bytes_per_texel: u32,
) -> RenderStats {
    let mut stats = RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes: u64::from(size.width)
            * u64::from(size.height)
            * u64::from(bytes_per_texel.max(1)),
        ..RenderStats::default()
    };
    match frame {
        Frame::Surface(surface) => {
            if surface.is_uploaded() {
                stats.present_mode = PresentMode::Upload;
                stats.readback_bytes = stats.target_bytes;
            } else {
                stats.present_mode = PresentMode::IoSurface;
                stats.readback_bytes = 0;
            }
        }
        #[cfg(feature = "readback-frames")]
        Frame::Readback(frame) => {
            stats.present_mode = PresentMode::Readback;
            stats.readback_bytes = frame.pixels.len() as u64;
        }
        _ => {}
    }
    stats
}

fn present_surface(view: &NativeRenderView, surface: &SharedSurface) {
    // SAFETY: the renderer keeps the IOSurface alive across this call, an
    // IOSurface is a valid CALayer contents object, and the reference is
    // retained for this call. No pixel mapping or CPU readback occurs on
    // this path.
    let object = unsafe { Retained::retain(surface.as_ptr().as_ptr().cast::<AnyObject>()) };
    let layer = view.layer();
    quiet(|| {
        // SAFETY: `object` holds a valid IOSurface.
        unsafe { layer.setContents(object.as_deref()) };
    });
}

#[cfg(feature = "readback-frames")]
use nsh_render_core::RenderFrame;
#[cfg(feature = "readback-frames")]
use objc2_core_foundation::CFRetained;
#[cfg(feature = "readback-frames")]
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetBytesPerRow,
    CGBitmapContextGetData, CGColorSpace, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};

#[cfg(feature = "readback-frames")]
fn present_readback(view: &NativeRenderView, frame: &RenderFrame) {
    let Some(image) = rgba_image(frame) else {
        return;
    };
    // SAFETY: a CGImage is a valid CALayer contents object, toll-free bridged
    // to AnyObject and retained for the duration of this call.
    let object =
        unsafe { Retained::retain((&*image as *const CGImage).cast_mut().cast::<AnyObject>()) };
    let layer = view.layer();
    quiet(|| {
        // SAFETY: `object` holds a valid CGImage.
        unsafe { layer.setContents(object.as_deref()) };
    });
}

#[cfg(feature = "readback-frames")]
pub(crate) fn rgba_image(frame: &RenderFrame) -> Option<CFRetained<CGImage>> {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        return None;
    }
    // SAFETY: an immutable Core Graphics constant.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    // SAFETY: Core Graphics allocates the destination pixels. Each source row
    // is copied into its own stride while the bitmap context remains alive.
    unsafe {
        let context = CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
        )?;
        let data = CGBitmapContextGetData(Some(&context)).cast::<u8>();
        if data.is_null() {
            return None;
        }
        let stride = CGBitmapContextGetBytesPerRow(Some(&context));
        let pixels = std::slice::from_raw_parts_mut(data, stride * height);
        for (row, source) in frame.pixels.chunks_exact(width * 4).enumerate() {
            pixels[row * stride..row * stride + width * 4].copy_from_slice(source);
        }
        CGBitmapContextCreateImage(Some(&context))
    }
}

#[cfg(test)]
mod tests {
    use std::ptr::NonNull;

    use nsh_render_core::PhysicalSize;

    use super::*;

    fn surface_frame(size: PhysicalSize) -> Frame {
        let ptr = NonNull::new(0x1000 as *mut std::ffi::c_void).unwrap();
        // SAFETY: the test only reads the frame's extent from the metadata.
        Frame::Surface(unsafe { SharedSurface::from_raw(ptr, size) })
    }

    fn uploaded_surface_frame(size: PhysicalSize) -> Frame {
        let ptr = NonNull::new(0x1000 as *mut std::ffi::c_void).unwrap();
        // SAFETY: as above; the marker is what this frame is about.
        Frame::Surface(unsafe { SharedSurface::uploaded(ptr, size) })
    }

    #[test]
    fn a_gpu_surface_reports_iosurface_and_no_readback() {
        let size = PhysicalSize::new(4, 2);
        let stats = frame_stats(&surface_frame(size), 9, 3, size, 4);
        assert_eq!(stats.present_mode, PresentMode::IoSurface);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.displayed, 9);
        assert_eq!(stats.generation, 3);
        assert_eq!(stats.target, size);
        assert_eq!(stats.target_bytes, 4 * 2 * 4);
    }

    #[test]
    fn a_cpu_source_surface_reports_the_frameworks_upload() {
        let size = PhysicalSize::new(4, 2);
        let stats = frame_stats(&uploaded_surface_frame(size), 1, 0, size, 4);
        assert_eq!(stats.present_mode, PresentMode::Upload);
        assert_eq!(stats.readback_bytes, 4 * 2 * 4);
    }
}
