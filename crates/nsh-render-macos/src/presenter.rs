//! The main-thread presenter: IOSurface/CGImage layer contents.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nsh_platform_macos::objc2::{DefinedClass, rc::Retained, runtime::AnyObject};
#[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
use nsh_render_core::RenderFrame;
use nsh_render_core::{
    EventSink, Frame, FrameDelivery, PresentMode, RenderEvent, RenderStats, SharedSurface,
};
#[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetBytesPerRow,
    CGBitmapContextGetData, CGColorSpace, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};

use crate::capture::capture_window;
use crate::view::NativeRenderView;

#[derive(Clone)]
pub(crate) struct MainThreadPresenter {
    address: usize,
    /// The thread the view was built on: the presenter may run a frame here
    /// directly, and only has to hop to the main queue from another one.
    main_thread: std::thread::ThreadId,
    pub(crate) alive: Arc<AtomicBool>,
    /// Where the per-frame statistics go.
    events: EventSink,
}

impl MainThreadPresenter {
    pub(crate) fn new(view: &NativeRenderView, events: EventSink) -> Self {
        Self {
            address: view as *const NativeRenderView as usize,
            main_thread: std::thread::current().id(),
            alive: Arc::new(AtomicBool::new(true)),
            events,
        }
    }

    /// Whether the calling thread is the one the view was built on.
    pub(crate) fn on_main_thread(&self) -> bool {
        std::thread::current().id() == self.main_thread
    }

    pub(crate) fn present(self, delivery: FrameDelivery) {
        // The frame sink already gated the generation; a queued hop can
        // still outlive the component, so the liveness check stays.
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: this method only runs on the main queue. The component owns
        // the view until its Drop sets `alive` false on that same thread, so a
        // queued presentation can never dereference the view after teardown.
        let view = unsafe { &*(self.address as *const NativeRenderView) };
        present(view, delivery, &self.events);
    }
}

// SAFETY: the address is only dereferenced by `present` on the main queue;
// cross-thread access to this value is limited to cloning and the alive flag.
unsafe impl Send for MainThreadPresenter {}
// SAFETY: the same main-queue-only dereference rule permits sharing the value.
unsafe impl Sync for MainThreadPresenter {}

fn present(view: &NativeRenderView, delivery: FrameDelivery, events: &EventSink) {
    let serial = delivery.serial();
    // The delivery is borrowed here and dropped at the end of the call:
    // that drop is the release a renderer's backpressure waits on,
    // after the layer took the frame's contents.
    let size = delivery.frame.size();
    match &delivery.frame {
        #[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
        Frame::Readback(frame) => present_readback(view, frame),
        Frame::Surface(surface) => present_surface(view, surface),
        _ => {}
    }
    emit_stats(events, &delivery, serial, size);
    let capture = view
        .ivars()
        .capture
        .borrow_mut()
        .take_if(|capture| capture.wants(serial));
    if let Some(capture) = capture {
        capture_window(view, capture.path());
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
) {
    let stats = frame_stats(&delivery.frame, serial, delivery.generation(), size);
    (events)(RenderEvent::Stats(stats));
}

/// The statistics one presented frame reports: the ground truth of the
/// presentation path, which a capability cannot express.
pub(crate) fn frame_stats(
    frame: &Frame,
    serial: u64,
    generation: u64,
    size: nsh_render_core::PhysicalSize,
) -> RenderStats {
    let mut stats = RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes: u64::from(size.width) * u64::from(size.height) * 4,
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
        #[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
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
    if let Some(layer) = view.layer() {
        // SAFETY: `object` holds a valid IOSurface.
        unsafe { layer.setContents(object.as_deref()) };
    }
}

#[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
fn present_readback(view: &NativeRenderView, frame: &RenderFrame) {
    let Some(image) = rgba_image(frame) else {
        return;
    };
    // SAFETY: a CGImage is a valid CALayer contents object, toll-free bridged
    // to AnyObject and retained for the duration of this call.
    let object =
        unsafe { Retained::retain((&*image as *const CGImage).cast_mut().cast::<AnyObject>()) };
    if let Some(layer) = view.layer() {
        // SAFETY: `object` holds a valid CGImage.
        unsafe { layer.setContents(object.as_deref()) };
    }
}

#[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
pub(crate) fn rgba_image(
    frame: &RenderFrame,
) -> Option<objc2_core_foundation::CFRetained<CGImage>> {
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
        let stats = frame_stats(&surface_frame(size), 9, 3, size);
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
        let stats = frame_stats(&uploaded_surface_frame(size), 1, 0, size);
        assert_eq!(stats.present_mode, PresentMode::Upload);
        assert_eq!(stats.readback_bytes, 4 * 2 * 4);
    }
}
