//! The main-thread presenter: IOSurface/CGImage layer contents.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use nsh_platform_macos::objc2::{DefinedClass, rc::Retained, runtime::AnyObject};
use nsh_render_core::{Frame, FrameDelivery, RenderFrame, SharedSurface};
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
    pub(crate) alive: Arc<AtomicBool>,
}

impl MainThreadPresenter {
    pub(crate) fn new(view: &NativeRenderView) -> Self {
        Self {
            address: view as *const NativeRenderView as usize,
            alive: Arc::new(AtomicBool::new(true)),
        }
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
        present(view, delivery);
    }
}

// SAFETY: the address is only dereferenced by `present` on the main queue;
// cross-thread access to this value is limited to cloning and the alive flag.
unsafe impl Send for MainThreadPresenter {}
// SAFETY: the same main-queue-only dereference rule permits sharing the value.
unsafe impl Sync for MainThreadPresenter {}

fn present(view: &NativeRenderView, delivery: FrameDelivery) {
    let serial = delivery.serial();
    // The delivery is borrowed here and dropped at the end of the call:
    // that drop is the release a frame source's backpressure waits on,
    // after the layer took the frame's contents.
    match &delivery.frame {
        Frame::Readback(frame) => present_readback(view, frame),
        Frame::Surface(surface) => present_surface(view, surface),
        _ => {}
    }
    let capture = view
        .ivars()
        .capture
        .borrow_mut()
        .take_if(|capture| capture.wants(serial));
    if let Some(capture) = capture {
        capture_window(view, capture.path());
    }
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
